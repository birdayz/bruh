//! Addressing an element instead of a pixel.
//!
//! A coordinate click is a guess read off a screenshot: it survives until the
//! layout shifts four pixels, the window is a different size, or the page
//! re-renders between the screenshot and the click. A ref is the element.
//!
//! Three decisions carry the reliability of this, and each one has an easier
//! wrong answer:
//!
//! - **Refs live in the page**, in one global the read installs. A navigation
//!   wipes them and an SPA re-render disconnects them, which is exactly when
//!   they should be gone. Keeping selectors on our side would let a stale ref
//!   match a *different* element on the new page and click it confidently.
//! - **A ref click is a real click.** It resolves to a point and fires the
//!   ordinary pointer sequence, rather than calling `el.click()`. Dispatching
//!   straight at the element bypasses whatever covers it, which reports success
//!   in precisely the case where a user would fail.
//! - **Frame offsets are accumulated.** A rect inside an iframe is relative to
//!   that frame's viewport; clicking it in the top-level frame's coordinates
//!   without adding the frame's own offset lands somewhere else entirely. This
//!   is where ref implementations quietly break, and one of the places a Google
//!   sign-in form lives.
//!
//! Everything here is a JavaScript string plus the parsing of what comes back,
//! so all of it is testable without a browser.

use anyhow::{Result, bail};
use serde_json::Value;

/// The sandbox global holding the last read's elements.
const TABLE: &str = "globalThis.__bruhRefs";

/// What counts as something a model might act on.
///
/// Broad on purpose: a `div` with a click handler is a button to everyone but
/// the DOM, and an application that hides its real controls behind `role`
/// attributes is the normal case rather than the exception.
pub(crate) const INTERACTIVE: &str = "a[href], area[href], button, input, select, textarea, summary, \
     [contenteditable=''], [contenteditable='true'], \
     [role=button], [role=link], [role=checkbox], [role=radio], [role=switch], \
     [role=tab], [role=menuitem], [role=menuitemcheckbox], [role=menuitemradio], \
     [role=option], [role=combobox], [role=textbox], [role=searchbox], \
     [role=slider], [role=spinbutton], [onclick], [tabindex]:not([tabindex='-1'])";

/// How many elements an explicit read may name. A menu-heavy application has
/// hundreds, and a list the model cannot read to the end is worse than a shorter
/// one it can act on.
pub const MAX_ELEMENTS: usize = 200;

/// How many the list that rides along on every action may name. Generous enough
/// to answer "what can I click", short enough to send on every call.
pub const MAX_TAGGING_ALONG: usize = 60;

/// Which part of the page a read covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Everything interactive, wherever it is. The default, because clicking a
    /// ref scrolls it into view — so an element below the fold is as usable as
    /// one on screen, and hiding it costs the model a scroll and a second read.
    Page,
    /// Only what is on screen, for when the page is enormous.
    Viewport,
    /// The nearest dialog, form or landmark around native focus.
    Focused,
}

/// How long a name may be before it stops being a name.
const NAME_MAX: usize = 80;

/// How much of a field's contents the list shows. Enough to recognise what is
/// in it, not enough for a filled-in textarea to be the whole list.
const VALUE_MAX: usize = 60;

/// A request for a page of an explicit read's immutable snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub scope: Scope,
    pub root_ref: Option<String>,
    pub cursor: Option<String>,
    pub max_items: usize,
}

/// The password and payment rule, shared by the agent's own reads (listing,
/// readback, page text) and the live viewer's page recorder: which fields
/// never show a value, and text with their values taken out.
pub(crate) const SENSITIVE_FIELD: &str = r#"
  // What a field is called, by its author and by what a person reads.
  const fieldName = (el) => [el.id, el.getAttribute('name'), el.getAttribute('aria-label'),
    el.getAttribute('placeholder'), ...[...(el.labels || [])].map(label => label.textContent)]
    .filter(Boolean).join(' ');
  // Split as forms name fields: `cardNumber1`, `CVVCode`, `otp1`, `card.number`.
  const fieldWords = (text) => text.replace(/([a-z])([A-Z])/g, '$1 $2').replace(/([A-Z]+)([A-Z][a-z])/g, '$1 $2')
    .replace(/([A-Za-z])(\d)/g, '$1 $2').toLowerCase().replace(/[_\-.[\]]/g, ' ');
  // One rule, tested on a field's name split into words (separators become
  // spaces) and as written (`CARDno`, which splitting would make `car dno`):
  // the terms count joined to anything
  // (`cardholdername`, `billingcard_number`, `CVVcode`, `paymentCcNumber`),
  // except where a term would run on into an ordinary word (`discardNotes`
  // is no card, `cc_notes` no card number). Expiry counts as `exp_month` and
  // `cardExp` too; and a card's number, expiry and code in German, Dutch,
  // French, Spanish, Italian and Portuguese, each with a label in the test.
  const PAYMENT = /card\s*(num|holder|name|verification|security)|card\s*no(?![a-z])|credit\s*card|debit\s*card|security\s*code|(expiry|expiration)\s*date|cvc|cvv|cvn|\bcsc|\bcc\s*(num|no(?![a-z]))|karten?\s*nummer|kreditkarte|kaart\s*nummer|num[eé]ro\s*de\s*(la\s*)?carte|n[uú]mero\s*de\s*(la\s*)?tarjeta|numero\s*(della\s*)?carta|n[uú]mero\s*do\s*cart[aã]o|pr[uü]f\s*nummer|sicherheits\s*code|cryptogramme|code\s*de\s*s[eé]curit[eé]|beveiligings\s*code|verificatie\s*code|c[oó]digo\s*de\s*(seguridad|seguran[cç]a|verificaci[oó]n)|codice\s*di\s*(sicurezza|verifica)|ablauf\s*datum|g[uü]ltig\s*bis|verval\s*datum|verloop\s*datum|geldig\s*tot|date\s*d.expiration|fecha\s*de\s*(vencimiento|caducidad|expiraci[oó]n)|data\s*di\s*scadenza|data\s*de\s*(vencimento|expira[cç][aã]o)|\bvalidade|(card|cc)\s*exp|\bexp\s*(month|year|mm|yy)(?![a-z])/;
  const sensitiveField = (el) => {
    if (!el) return false;
    if (typeof globalThis !== 'undefined' && globalThis.__bruhInjectedSecrets && globalThis.__bruhInjectedSecrets.has(el)) return true;
    if (el.ownerDocument && el.ownerDocument.defaultView && el.ownerDocument.defaultView.__bruhInjectedSecrets && el.ownerDocument.defaultView.__bruhInjectedSecrets.has(el)) return true;
    if ((el.getAttribute('type') || '').toLowerCase() === 'password') return true;
    const autocomplete = (el.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/);
    if (autocomplete.some(token => token.startsWith('cc-'))) return true;
    const named = fieldName(el);
    const written = named.toLowerCase();
    return [fieldWords(named), written].some(form => PAYMENT.test(form));
  };
  const safeText = (root) => {
    if (sensitiveField(root)) return '(sensitive value not shown)';
    let text = root.innerText || root.textContent || '';
    for (const el of root.querySelectorAll('*')) {
      if (!sensitiveField(el)) continue;
      const value = el.isContentEditable ? (el.innerText || el.textContent || '') : el.value;
      if (value) text = text.split(value).join('(sensitive value not shown)');
    }
    return text;
  };
"#;

const FRAME_OFFSET: &str = r#"
  const frameChain = (el) => {
    const chain = [];
    let win = el.ownerDocument.defaultView;
    while (win && win.frameElement) { chain.push(win.frameElement); win = win.parent; }
    return chain;
  };
  const offsetOf = (el) => {
    let x = 0, y = 0;
    for (const frame of frameChain(el)) {
      const r = frame.getBoundingClientRect();
      x += r.left; y += r.top;
    }
    return { x, y };
  };
  // Containment across shadow boundaries. `a.contains(b)` stops at a shadow
  // root, so a button inside a web component is "not inside" the host that a
  // hit test reports for it.
  const composedContains = (a, b) => {
    for (let n = b; n; n = n.parentNode || n.host) if (n === a) return true;
    return false;
  };
  const squash = (s) => String(s || '').replace(/\s+/g, ' ').trim();
  // What a screen reader would call it, in the order the spec resolves it:
  // aria-labelledby, aria-label, the <label> for it, alt, then placeholder and
  // title, then the content — where an icon button's content is its SVG title
  // or its image's alt, not the empty string innerText gives.
  const contentName = (e) => {
    const own = sensitiveField(e) ? '' : squash(safeText(e));
    if (own) return own;
    const parts = [];
    for (const d of e.querySelectorAll('img[alt], [aria-label], svg > title')) {
      parts.push(d.tagName.toLowerCase() === 'title' ? d.textContent : (d.getAttribute('alt') || d.getAttribute('aria-label')));
    }
    return squash(parts.join(' '));
  };
  const nameOf = (e) => {
    const root = e.getRootNode();
    const by = e.getAttribute('aria-labelledby');
    if (by && root.getElementById) {
      const text = by.split(/\s+/).map(id => { const t = root.getElementById(id); return t ? safeText(t) : ''; });
      const s = squash(text.join(' '));
      if (s) return s;
    }
    const label = squash(e.getAttribute('aria-label'));
    if (label) return label;
    if (e.labels && e.labels.length) {
      // The label's text minus the control's own value, for `<label>Remember me <input></label>`.
      const s = squash([...e.labels].map(l => safeText(l)).join(' '));
      if (s) return s;
    }
    const alt = squash(e.getAttribute('alt'));
    if (alt) return alt;
    const tag = e.tagName.toLowerCase();
    const type = (e.getAttribute('type') || '').toLowerCase();
    if (tag === 'input' && (type === 'submit' || type === 'button' || type === 'reset') && e.value) return squash(e.value);
    const hint = squash(e.getAttribute('placeholder') || e.getAttribute('title'));
    if (hint) return hint;
    if (tag === 'input' || tag === 'textarea' || tag === 'select') return '';
    return contentName(e);
  };
  const describe = (e) => {
    if (!e) return 'nothing';
    const name = nameOf(e).slice(0, 60);
    return e.tagName.toLowerCase() + (e.id ? '#' + e.id : '') + (name ? ' "' + name + '"' : '');
  };
"#;

/// Whether a connected node still belongs to the actively rendered frame tree.
/// Firefox can leave old frame documents' nodes connected after navigation.
const ACTIVE_ROOT: &str = r#"
  const activeRoot = (node) => {
    if (!node.isConnected) return false;
    let doc = node.nodeType === 9 ? node : node.ownerDocument;
    for (let depth = 0; doc && depth < 20; depth++) {
      if (doc === document) return true;
      try {
        const frame = doc.defaultView && doc.defaultView.frameElement;
        if (!frame || !frame.isConnected || frame.contentDocument !== doc) return false;
        doc = frame.ownerDocument;
      } catch (e) { return false; }
    }
    return false;
  };
"#;

/// Install a fresh ref table and describe what is in it.
///
/// `all` includes elements outside the viewport; without it the read describes
/// what the screenshot shows, which is what the model is looking at.
///
/// Same-origin iframes are read too, because a sign-in form is often in one.
/// Cross-origin frames are counted and reported rather than listed: a ref is
/// an index into a table in one realm, and a ref into another realm would need
/// every ref action to carry a context and a frame offset. The model falls
/// back to coordinates there rather than concluding the page is empty. Open shadow roots are walked, because
/// that is where the controls of any component-built site live, and
/// `querySelectorAll` on the document sees none of them.
pub fn read_page(scope: Scope, cap: usize) -> String {
    read_script(scope, cap, None, None, false)
}

/// Explicit reads keep their snapshot until a new explicit read or DOM change.
pub fn read_snapshot(read: &Read) -> Result<String> {
    let root = read.root_ref.as_deref().map(index_of).transpose()?;
    Ok(read_script(
        read.scope,
        read.max_items,
        root.zip(read.root_ref.as_deref()),
        read.cursor.as_deref(),
        true,
    ))
}

fn read_script(
    scope: Scope,
    cap: usize,
    root: Option<(usize, &str)>,
    cursor: Option<&str>,
    snapshot: bool,
) -> String {
    let all = scope != Scope::Viewport;
    let focused = scope == Scope::Focused;
    let cursor = serde_json::to_string(&cursor).expect("cursor is JSON");
    let root_index = root.map_or("null".to_string(), |(index, _)| index.to_string());
    let root_namespace = serde_json::to_string(&root.and_then(|(_, name)| namespace_of(name)))
        .expect("namespace is JSON");
    format!(
        r##"(() => {{
  {FRAME_OFFSET}
  {SENSITIVE_FIELD}
  const cursor = {cursor};
  const snapshot = {snapshot};
  const pageOf = (s, start) => {{
    const end = Math.min(s.lines.length, start + {cap});
    return JSON.stringify({{
      lines: s.lines.slice(start, end), more: s.lines.length - end, blocked: s.blocked,
      truncated: end < s.lines.length,
      next_cursor: end < s.lines.length ? s.id + ':' + end : null,
    }});
  }};
  let continuation = null, start = 0;
  const invalidate = (s) => {{
    for (const observer of s.observers || []) observer.disconnect();
    const id = s.id;
    // Retain only a cursor tombstone. In particular, release obsolete frame
    // documents and detached subtrees even if no explicit read follows.
    for (const key of Object.keys(s)) delete s[key];
    s.id = id;
    s.stale = true;
  }};
  const stale = (s) => {{
    invalidate(s);
    return JSON.stringify({{ refused: 'stale read_page cursor: the page changed — start a fresh read_page without cursor' }});
  }};
  if (cursor !== null) {{
    const s = globalThis.__bruhReadSnapshot;
    if (!s || typeof cursor !== 'string' || !cursor.startsWith(s.id + ':'))
      return JSON.stringify({{ refused: 'invalid or stale read_page cursor — start a fresh read_page without cursor' }});
    if (s.stale) return stale(s);
    const suffix = cursor.slice(s.id.length + 1);
    start = Number(suffix);
    const changed = s.observers.some(o => o.takeRecords().length > 0);
    if (changed || s.elements.some(el => !el.isConnected)) return stale(s);
    if (!/^[1-9][0-9]*$/.test(suffix) || !Number.isSafeInteger(start) || start >= s.lines.length)
      return JSON.stringify({{ refused: 'invalid read_page cursor offset — start a fresh read_page without cursor' }});
    continuation = s;
  }}

  const all = continuation ? continuation.all : {all};
  const focused = !continuation && {focused};
  const rootIndex = {root_index};
  let root = continuation ? continuation.root : document;
  if (!continuation && rootIndex !== null) {{
    if ({root_namespace} !== globalThis.__bruhRefNamespace)
      return JSON.stringify({{ refused: 'root_ref belongs to a different page — read_page again for fresh refs' }});
    root = {TABLE} && {TABLE}[rootIndex];
    if (!root || !root.isConnected)
      return JSON.stringify({{ refused: 'root_ref is missing or stale — read_page again for fresh refs' }});
  }} else if (focused) {{
    let active = document.activeElement;
    for (let depth = 0; active && depth < 20; depth++) {{
      if (active.shadowRoot && active.shadowRoot.activeElement) {{ active = active.shadowRoot.activeElement; continue; }}
      try {{
        if (active.contentDocument && active.contentDocument.activeElement) {{ active = active.contentDocument.activeElement; continue; }}
      }} catch (e) {{}}
      break;
    }}
    const landmark = 'dialog, [role=dialog], [role=alertdialog], form, [role=form], main, [role=main], nav, [role=navigation], aside, [role=complementary], [role=region], search, [role=search], [role=banner], [role=contentinfo], section[aria-label], section[aria-labelledby]';
    const parent = (el) => el.assignedSlot || el.parentElement || (el.getRootNode && el.getRootNode().host);
    const isLandmark = (el) => {{
      if (!el.matches) return false;
      if (el.matches(landmark)) return true;
      if (!el.matches('header, footer') || el.hasAttribute('role')) return false;
      // Native headers/footers are banner/contentinfo only outside sectioning
      // containers in their own document (including composed shadow ancestry).
      for (let ancestor = parent(el); ancestor; ancestor = parent(ancestor)) {{
        if (ancestor.matches('article, aside, main, nav, section, [role=article], [role=complementary], [role=main], [role=navigation], [role=region]')) return false;
      }}
      return true;
    }};
    for (let el = active; el; el = parent(el)
      || (el.ownerDocument && el.ownerDocument.defaultView && el.ownerDocument.defaultView.frameElement)) {{
      if (isLandmark(el)) {{ root = el; break; }}
    }}
    if (root === document) root = document.querySelector('main, [role=main]') || document;
  }}
  {ACTIVE_ROOT}
  if (!activeRoot(root)) {{
    if (continuation) return stale(continuation);
    return JSON.stringify({{ refused: 'root_ref is stale: its frame document was replaced — read_page again for fresh refs' }});
  }}
  let blocked = 0;
  const vw = window.innerWidth, vh = window.innerHeight;
  // On screen first, then the rest, each in document order. The cap then trims
  // what is furthest from the model's attention rather than whatever the DOM
  // happened to put last.
  const here = [], elsewhere = [];

  // The table survives between reads, and an element that is read again keeps
  // the number it had. Re-indexing per read is what makes an issued ref mean
  // something different every snapshot, which is a trap for a model that read
  // the list one turn ago.
  if (!Array.isArray({TABLE})) {TABLE} = [];
  const unique = () => [...crypto.getRandomValues(new Uint32Array(4))]
    .map(n => n.toString(16).padStart(8, '0')).join('-');
  const namespace = globalThis.__bruhRefNamespace || (globalThis.__bruhRefNamespace = unique());
  const refs = {TABLE};
  // Release disconnected nodes and obsolete frame documents, whose nodes may
  // still report isConnected. Keep their slots so numbers are never recycled.
  for (let i = 0; i < refs.length; i++) if (refs[i] && !activeRoot(refs[i])) refs[i] = null;
  const numberOf = (el) => {{
    const at = refs.indexOf(el);
    return at >= 0 ? at : refs.push(el) - 1;
  }};

  // Document order, through open shadow roots: a component's controls come
  // where the component is, not in a heap at the end.
  const found = [], observed = [], visited = new Set(), roots = new Set();
  const walk = (node, depth = 0) => {{
    if (roots.has(node)) return;
    roots.add(node);
    observed.push(node);
    const visit = (el) => {{
      if (visited.has(el)) return;
      visited.add(el);
      if (el.matches({INTERACTIVE:?})) found.push(el);
      if (el.shadowRoot) walk(el.shadowRoot, depth);
      if (/^(IFRAME|FRAME)$/.test(el.tagName)) {{
        try {{
          if (el.contentDocument) {{ if (depth < {FRAME_DEPTH}) walk(el.contentDocument, depth + 1); }}
          else blocked++;
        }} catch (e) {{ blocked++; }}
      }}
      if (el.tagName === 'SLOT') {{
        const assigned = el.assignedNodes({{ flatten: true }});
        if (assigned.length) {{
          // Assigned light-DOM subtrees can live outside the selected shadow
          // container. Discover and observe them as roots, not just children.
          for (const child of assigned) walk(child, depth);
          return;
        }}
      }}
      for (const child of el.children) visit(child);
    }};
    if (node.nodeType === 1) visit(node);
    else for (const el of node.children || []) visit(el);
  }};
  walk(root);

  for (const el of found) {{
      const r = el.getBoundingClientRect();
      if (r.width <= 0 || r.height <= 0) continue;
      const st = (el.ownerDocument.defaultView || window).getComputedStyle(el);
      if (st.visibility === 'hidden' || st.display === 'none' || Number(st.opacity) === 0) continue;

      // In the top-level coordinate space, which is the one clicks use.
      const o = offsetOf(el);
      const top = r.top + o.y, left = r.left + o.x;
      const onScreen = top + r.height > 0 && left + r.width > 0 && top < vh && left < vw;
      if (!all && !onScreen) continue;

      const tag = el.tagName.toLowerCase();
      const type = (el.getAttribute('type') || '').toLowerCase();
      const role = el.getAttribute('role') || (
        tag === 'a' ? 'link' :
        tag === 'button' ? 'button' :
        tag === 'select' ? 'combobox' :
        tag === 'textarea' ? 'textbox' :
        tag === 'input' ? (
          type === 'checkbox' ? 'checkbox' :
          type === 'radio' ? 'radio' :
          type === 'submit' || type === 'button' || type === 'reset' ? 'button' :
          type || 'textbox'
        ) : tag);

      const name = nameOf(el).slice(0, {NAME_MAX});

      // What it holds, apart from what it is called. A model told
      // `textbox "Ada Lovelace"` cannot tell the label from the contents; told
      // `textbox "Full name" = "Ada Lovelace"` it can. A password is never
      // shown: the list goes into a transcript.
      let value = null;
      if (sensitiveField(el)) {{
        value = (el.isContentEditable ? el.innerText : el.value) ? '(filled)' : null;
      }} else if (tag === 'select') {{
        const picked = [...el.selectedOptions].map(o => o.text);
        value = squash(picked.join(', '));
      }} else if ((tag === 'input' && type !== 'checkbox' && type !== 'radio' && type !== 'submit'
                  && type !== 'button' && type !== 'reset' && type !== 'file') || tag === 'textarea') {{
        value = squash(el.value);
      }} else if (el.isContentEditable) {{
        value = squash(el.innerText);
      }}
      if (value === '') value = null;
      if (value && value !== '(filled)') {{
        value = JSON.stringify(value.length > {VALUE_MAX} ? value.slice(0, {VALUE_MAX}) + '…' : value);
      }}

      const state = [];
      if (el.checked) state.push('checked');
      if (el.disabled || el.getAttribute('aria-disabled') === 'true') state.push('disabled');
      if (el.getAttribute('aria-expanded') === 'true') state.push('expanded');
      if (el.getAttribute('aria-selected') === 'true') state.push('selected');
      if (el.ownerDocument !== document) state.push('in frame');
      if (!onScreen) state.push('off-screen');

      (onScreen ? here : elsewhere).push(
        role + (name ? ' "' + name + '"' : '') + ' [ref_' + namespace + '_' + numberOf(el) + ']'
        + (value ? ' = ' + value : '')
        + (state.length ? ' (' + state.join(', ') + ')' : ''));
  }}

  const lines = here.concat(elsewhere);
  if (continuation) {{
    // Observers do not see attachShadow, frame document replacement or native
    // value/checked/selected properties. Rewalk the current graph and compare
    // the same serialized state as the original read, then serve its old slice.
    const s = continuation;
    if (blocked !== s.blocked || observed.length !== s.graph.length
      || observed.some((node, i) => node !== s.graph[i])
      || lines.length !== s.lines.length || lines.some((line, i) => line !== s.lines[i]))
      return stale(s);
    return pageOf(s, start);
  }}
  if (snapshot) {{
    const previous = globalThis.__bruhReadSnapshot;
    if (previous) invalidate(previous);
    const s = {{ id: unique(), lines, blocked, elements: found, root, all, graph: observed, stale: false, observers: [] }};
    // Observe the entire owning document too: removing or hiding the root must
    // invalidate a scoped snapshot just like editing one of its descendants.
    const roots = new Set([document, root.ownerDocument || document, ...observed]);
    for (const node of roots) {{
      const o = new MutationObserver(() => invalidate(s));
      o.observe(node, {{ subtree: true, childList: true, attributes: true, characterData: true }});
      s.observers.push(o);
    }}
    globalThis.__bruhReadSnapshot = s;
    return pageOf(s, 0);
  }}
  return JSON.stringify({{ lines: lines.slice(0, {cap}), more: Math.max(0, lines.length - {cap}), blocked }});
}})()"##
    )
}

/// The page as text, including what `innerText` cannot see.
///
/// `document.body.innerText` stops at every shadow boundary and every frame,
/// which on a component-built page is most of the words. Open shadow roots are
/// appended after the body in document order, and same-origin frames after
/// that, each announced — the reader loses where a component sat in the flow,
/// but keeps what it said, which is the part a question is about.
pub fn page_text() -> String {
    let script = r##"(() => {
  /* sensitive helpers */
  const parts = [];
  const shadows = [];
  const hosts = (root) => {
    for (const el of root.querySelectorAll('*')) {
      if (el.shadowRoot) { shadows.push(el); hosts(el.shadowRoot); }
    }
  };
  // A shadow root's own <style> is not text, and innerText of an element
  // that does not render is its raw textContent: skip both, and hosts that
  // do not render at all.
  const rendered = (el) => !el.checkVisibility || el.checkVisibility();
  const textOf = (root) => [...root.children]
    .filter(c => !/^(STYLE|SCRIPT|TEMPLATE|LINK|NOSCRIPT)$/.test(c.tagName) && rendered(c))
    .map(c => safeText(c)).join('\n').trim();
  if (document.body) {
    parts.push(safeText(document.body));
    hosts(document.body);
  }
  for (const host of shadows) {
    if (!rendered(host)) continue;
    const text = textOf(host.shadowRoot);
    if (text) parts.push('[in <' + host.tagName.toLowerCase() + '>]\n' + text);
  }
  for (const frame of document.querySelectorAll('iframe, frame')) {
    try {
      const body = frame.contentDocument && frame.contentDocument.body;
      if (body && body.innerText.trim()) parts.push('[in frame ' + (frame.src || frame.id || '') + ']\n' + safeText(body));
    } catch (e) {}
  }
  return parts.join('\n\n');
})()"##;
    script.replace("/* sensitive helpers */", SENSITIVE_FIELD)
}

/// The page's main content as text: the `main` landmark (or the one
/// substantial `article`, or the body), without navigation, header, footer,
/// sidebars, dialogs (consent banners are dialogs or fixed overlays) and
/// advertising, recognised by landmark, role, and the names consent and ad
/// vendors give their elements. Open shadow roots inside the content are
/// read in place; frames are not read at all. A heuristic, like any reader
/// mode: when it finds nothing, it returns the body's text instead.
pub fn main_text() -> String {
    let script = r##"(() => {
  /* sensitive helpers */
  const FURNITURE = 'nav,header,footer,aside,dialog,menu,form[role=search],[role=dialog],[role=alertdialog],'
    + '[aria-modal=true],[role=banner],[role=navigation],[role=contentinfo],[role=complementary],[role=search],'
    + '[hidden],[aria-hidden=true],script,style,noscript,template,iframe,frame,object,embed,svg,canvas,button,select';
  const NOISE = /(^|[\s_-])(consent|cookies?|gdpr|cmp|onetrust|didomi|usercentrics|quantcast|privacy-?banner|ads?|advert\w*|sponsor\w*|promo\w*|banners?|popup|modal|overlay|newsletter|share|social|related|recommend\w*|sidebar|breadcrumbs?|outbrain|taboola|teads|paywall)($|[\s_-])/i;
  const VENDOR = /^(cnx|ad|ads|gpt|google|taboola|outbrain|teads|primis|aniview|vidazoo)-|-(ad|ads)(-|$)/;
  const noisy = (el) => {
    // An article's own header holds its title, and its footer its byline.
    if (el.matches('header,footer') && el.parentElement && el.parentElement.closest('article')) return false;
    if (el.matches(FURNITURE)) return true;
    if (VENDOR.test(el.localName)) return true;
    const names = (el.id || '') + ' ' + (typeof el.className === 'string' ? el.className : '');
    if (NOISE.test(names)) return true;
    const style = getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden') return true;
    // A consent or ad overlay sits on top of the page, fixed in place.
    return (style.position === 'fixed' || style.position === 'sticky') && el !== document.body;
  };
  const visible = (el) => !el.checkVisibility || el.checkVisibility();
  const roots = [...document.querySelectorAll('main,[role=main]')].filter(visible);
  const articles = [...document.querySelectorAll('article')].filter(visible)
    .filter(a => (a.innerText || '').trim().length >= 200);
  const root = roots[0] || (articles.length === 1 ? articles[0] : null) || document.body;
  if (!root) return '';
  const blocky = (el) => !getComputedStyle(el).display.startsWith('inline');
  const clean = (el) => {
    for (const child of el.querySelectorAll('*')) {
      if (child.shadowRoot || noisy(child)) return false;
    }
    return true;
  };
  const read = (node) => {
    if (node.nodeType === Node.TEXT_NODE) return node.textContent.replace(/\s+/g, ' ');
    if (node.nodeType !== Node.ELEMENT_NODE) return '';
    if (node !== root && noisy(node)) return '';
    if (!node.shadowRoot && node.tagName !== 'SLOT' && clean(node)) {
      const text = safeText(node);
      return blocky(node) ? '\n' + text + '\n' : text;
    }
    let children = node.shadowRoot ? node.shadowRoot.childNodes : node.childNodes;
    if (node.tagName === 'SLOT' && node.assignedNodes({ flatten: true }).length) children = node.assignedNodes({ flatten: true });
    const text = [...children].map(read).join('');
    return blocky(node) ? '\n' + text + '\n' : text;
  };
  let text = read(root).split('\n').map(line => line.trim()).join('\n').replace(/\n{3,}/g, '\n\n').trim();
  if (!text && document.body) text = safeText(document.body).trim();
  return text;
})()"##;
    script.replace("/* sensitive helpers */", SENSITIVE_FIELD)
}

/// Shared by the scroll scripts: the thing a wheel at a point would move.
///
/// The innermost scrollable ancestor of whatever is under the point — through
/// same-origin frames and open shadow roots — or the page when nothing nearer
/// scrolls. This is what "did the scroll work" has to be measured against: a
/// chat's message list moving is success, and the page standing still while it
/// does is not a failure.
const SCROLLER_AT: &str = r#"
  const scrollerAt = (x, y) => {
    let doc = document, el = document.elementFromPoint(x, y);
    // Into a frame, and into a component, until the point is on a leaf.
    for (let guard = 0; el && guard < 20; guard++) {
      const tag = el.tagName && el.tagName.toLowerCase();
      if ((tag === 'iframe' || tag === 'frame') && el.contentDocument) {
        const r = el.getBoundingClientRect();
        x -= r.left; y -= r.top; doc = el.contentDocument;
        const inner = doc.elementFromPoint(x, y);
        if (!inner) break;
        el = inner; continue;
      }
      if (el.shadowRoot) {
        const inner = el.shadowRoot.elementFromPoint(x, y);
        if (inner && inner !== el) { el = inner; continue; }
      }
      break;
    }
    const page = doc.scrollingElement || doc.documentElement;
    for (let n = el; n && n !== page && n !== doc.body; n = n.parentElement || (n.parentNode && n.parentNode.host)) {
      if (n.nodeType !== 1) continue;
      const st = (n.ownerDocument.defaultView || window).getComputedStyle(n);
      const scrolls = /(auto|scroll|overlay)/.test(st.overflowY + ' ' + st.overflowX);
      if (scrolls && (n.scrollHeight > n.clientHeight + 1 || n.scrollWidth > n.clientWidth + 1)) return { el: n, page: false };
    }
    return { el: page, page: true };
  };
  const stateOf = (s) => ({
    what: s.page ? (s.el.ownerDocument === document ? 'the page' : 'the frame') : describe(s.el),
    top: Math.round(s.el.scrollTop), left: Math.round(s.el.scrollLeft),
    maxTop: Math.max(0, s.el.scrollHeight - s.el.clientHeight),
    maxLeft: Math.max(0, s.el.scrollWidth - s.el.clientWidth),
  });
"#;

/// Where the scroller under a point stands.
pub fn scroll_state(x: i64, y: i64) -> String {
    format!(
        r##"(() => {{
  {FRAME_OFFSET}
  {SENSITIVE_FIELD}
  {SCROLLER_AT}
  return JSON.stringify(stateOf(scrollerAt({x}, {y})));
}})()"##
    )
}

/// Move the scroller under a point directly, for when the wheel did not.
///
/// An extension can eat wheel events — Tridactyl does — and a page can
/// `preventDefault` them to run its own scrolling, which a synthetic wheel may
/// not trigger. The user's intent was "move this by that much", and that can
/// be done without a wheel.
pub fn scroll_by(x: i64, y: i64, delta_x: i64, delta_y: i64) -> String {
    format!(
        r##"(() => {{
  {FRAME_OFFSET}
  {SENSITIVE_FIELD}
  {SCROLLER_AT}
  const s = scrollerAt({x}, {y});
  s.el.scrollBy({{ left: {delta_x}, top: {delta_y}, behavior: 'instant' }});
  return JSON.stringify(stateOf(s));
}})()"##
    )
}

/// How far through nested cross-origin frames the tool follows a point or a
/// read. Real pages nest two deep at most; the guard is for a page that nests
/// itself.
pub const FRAME_DEPTH: usize = 5;

/// How many cross-origin frames `text` reads. An ad-heavy page has dozens, and
/// each is a round trip.
pub const MAX_FRAMES: usize = 20;

/// What a frame is called in a result: its origin, which is what the model can
/// recognise — or the scheme of an opaque one, since `data:` URLs are whole
/// documents and `null` says nothing.
const FRAME_LABEL: &str = r#"
  const frameLabel = (f) => {
    try {
      const u = new URL(f.src || 'about:blank', f.ownerDocument.baseURI);
      if (u.origin && u.origin !== 'null') return u.origin;
      return u.protocol;
    } catch (e) { return f.id ? 'iframe#' + f.id : 'iframe'; }
  };
  const readable = (f) => { try { return f.contentDocument; } catch (e) { return null; } };
"#;

/// The cross-origin frame under a point, if the point is over one.
///
/// Follows the point the way [`SCROLLER_AT`] does — through same-origin frames
/// and open shadow roots — and stops at the first frame whose document the
/// page cannot reach. It answers with the frame's `contentWindow`, which BiDi
/// serializes as the child's browsing context id: the one thing the page can
/// hand over about a frame it cannot read, and all the protocol needs to
/// evaluate there. The point comes back in the frame's own coordinates, past
/// its border and padding. `null` when the point is on something readable.
pub fn cross_frame_at(x: i64, y: i64) -> String {
    format!(
        r##"(() => {{
  {FRAME_LABEL}
  const crossFrameAt = (x, y) => {{
    let el = document.elementFromPoint(x, y);
    for (let guard = 0; el && guard < 20; guard++) {{
      const tag = el.tagName && el.tagName.toLowerCase();
      if (tag === 'iframe' || tag === 'frame') {{
        const r = el.getBoundingClientRect();
        const st = (el.ownerDocument.defaultView || window).getComputedStyle(el);
        x -= r.left + el.clientLeft + (parseFloat(st.paddingLeft) || 0);
        y -= r.top + el.clientTop + (parseFloat(st.paddingTop) || 0);
        const doc = readable(el);
        if (!doc) return el.contentWindow ? [el.contentWindow, Math.round(x), Math.round(y), frameLabel(el)] : null;
        const inner = doc.elementFromPoint(x, y);
        if (!inner) return null;
        el = inner; continue;
      }}
      if (el.shadowRoot) {{
        const inner = el.shadowRoot.elementFromPoint(x, y);
        if (inner && inner !== el) {{ el = inner; continue; }}
      }}
      return null;
    }}
    return null;
  }};
  return crossFrameAt({x}, {y});
}})()"##
    )
}

/// Every cross-origin frame in the page, as `[contentWindow, label]` pairs:
/// the ones the page itself cannot read, found through same-origin frames and
/// open shadow roots.
pub fn cross_frames() -> String {
    format!(
        r##"(() => {{
  {FRAME_LABEL}
  const crossFrames = () => {{
    const out = [];
    const visit = (root, depth) => {{
      for (const f of root.querySelectorAll('iframe, frame')) {{
        if (out.length >= {MAX_FRAMES}) return;
        const doc = readable(f);
        if (doc) {{ if (depth < {FRAME_DEPTH}) visit(doc, depth + 1); }}
        else if (f.contentWindow) out.push([f.contentWindow, frameLabel(f)]);
      }}
      for (const el of root.querySelectorAll('*')) if (el.shadowRoot) visit(el.shadowRoot, depth);
    }};
    visit(document, 0);
    return out;
  }};
  return crossFrames();
}})()"##
    )
}

/// Every child frame the page itself can name: `contentWindow` of each
/// `iframe`/`frame` in this document and its open shadow roots. A child
/// browsing context missing from this list sits in a closed shadow root —
/// as challenge widgets (Cloudflare Turnstile) deliberately do.
pub const REACHABLE_FRAMES: &str = r#"(() => {
  const out = [];
  const visit = (root) => {
    for (const f of root.querySelectorAll('iframe, frame')) if (f.contentWindow) out.push(f.contentWindow);
    for (const el of root.querySelectorAll('*')) if (el.shadowRoot) visit(el.shadowRoot);
  };
  visit(document);
  return out;
})()"#;

/// The browsing contexts in what [`REACHABLE_FRAMES`] evaluated to.
pub fn parse_windows(v: &serde_json::Value) -> Vec<String> {
    v["value"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(window_context)
        .collect()
}

/// A document's viewport on screen, in CSS pixels: `[left, top, width,
/// height]`. Firefox answers `mozInnerScreenX/Y` inside any frame, which is
/// how a frame the parent cannot see is still placed in the parent.
pub const INNER_SCREEN: &str = "[mozInnerScreenX, mozInnerScreenY, innerWidth, innerHeight]";

/// Listen, in the document of a frame under a point, for a pointer arriving:
/// whether input sent to an ancestor document reaches this one (`route` in the
/// crate root). Trusted moves only — a page's own synthetic ones say nothing
/// about where Firefox sends input. Installed in the tool's sandbox, so the
/// page never sees the listener or the flag.
pub const POINTER_PROBE: &str = r#"(() => {
  const old = globalThis.__bruhPointerProbe;
  if (old) old.stop();
  const probe = { heard: false };
  const hear = (e) => { if (e.isTrusted) probe.heard = true; };
  const types = ['mousemove', 'pointermove'];
  for (const type of types) window.addEventListener(type, hear, true);
  probe.stop = () => { for (const type of types) window.removeEventListener(type, hear, true); };
  globalThis.__bruhPointerProbe = probe;
  return true;
})()"#;

/// Whether [`POINTER_PROBE`] heard a pointer since it was installed or last
/// asked, and start listening afresh.
pub const POINTER_HEARD: &str = r#"(() => {
  const probe = globalThis.__bruhPointerProbe;
  const heard = !!(probe && probe.heard);
  if (probe) probe.heard = false;
  return heard;
})()"#;

/// Take [`POINTER_PROBE`] down again.
pub const POINTER_PROBE_END: &str = r#"(() => {
  const probe = globalThis.__bruhPointerProbe;
  if (probe) probe.stop();
  delete globalThis.__bruhPointerProbe;
  return true;
})()"#;

/// The four numbers of [`INNER_SCREEN`].
pub fn parse_inner_screen(v: &serde_json::Value) -> Option<[f64; 4]> {
    let items = v["value"].as_array()?;
    let mut out = [0.0; 4];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = item["value"].as_f64()?;
    }
    (items.len() == 4).then_some(out)
}

/// A cross-origin frame, as the protocol addresses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The child browsing context, to evaluate in.
    pub context: String,
    pub label: String,
}

/// A point that landed in a cross-origin frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameAt {
    /// Over something the page can read: stay where you are.
    Here,
    /// In this frame, at this point in its own coordinates.
    Frame { frame: Frame, x: i64, y: i64 },
    /// Over a cross-origin frame the browser would not name a context for.
    Unaddressable(String),
}

/// A `window` remote value's browsing context.
fn window_context(v: &serde_json::Value) -> Option<String> {
    (v["type"] == "window")
        .then(|| v["value"]["context"].as_str().map(str::to_string))
        .flatten()
}

fn string_of(v: &serde_json::Value) -> String {
    v["value"].as_str().unwrap_or("a frame").to_string()
}

/// What [`cross_frame_at`] evaluated to, as a BiDi remote value.
pub fn parse_frame_at(v: &serde_json::Value) -> FrameAt {
    if v["type"] != "array" {
        return FrameAt::Here;
    }
    let items = v["value"].as_array().cloned().unwrap_or_default();
    let label = items
        .get(3)
        .map(string_of)
        .unwrap_or_else(|| "a frame".into());
    let num = |i: usize| {
        items
            .get(i)
            .and_then(|n| n["value"].as_f64())
            .map(|n| n.round() as i64)
    };
    match (items.first().and_then(window_context), num(1), num(2)) {
        (Some(context), Some(x), Some(y)) => FrameAt::Frame {
            frame: Frame { context, label },
            x,
            y,
        },
        _ => FrameAt::Unaddressable(label),
    }
}

/// What [`cross_frames`] evaluated to: each frame, or its label alone when the
/// browser would not say which context it is.
pub fn parse_frames(v: &serde_json::Value) -> Vec<std::result::Result<Frame, String>> {
    v["value"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|pair| {
            let items = pair["value"].as_array().cloned().unwrap_or_default();
            let label = items
                .get(1)
                .map(string_of)
                .unwrap_or_else(|| "a frame".into());
            match items.first().and_then(window_context) {
                Some(context) => Ok(Frame { context, label }),
                None => Err(label),
            }
        })
        .collect()
}

/// A scroller measured inside a cross-origin frame, named so that the frame is
/// the subject: its document is "the page" only to itself.
pub fn in_frame(what: &str, label: &str) -> String {
    match what {
        "the page" => format!("the frame ({label})"),
        other => format!("{other} in the frame ({label})"),
    }
}

/// What a scroller reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scrolled {
    pub what: String,
    pub top: i64,
    pub left: i64,
    pub max_top: i64,
    pub max_left: i64,
}

pub fn parse_scrolled(raw: &str) -> Result<Scrolled> {
    let v: Value = serde_json::from_str(raw)?;
    let (Some(top), Some(left)) = (v["top"].as_i64(), v["left"].as_i64()) else {
        bail!("the page answered without a scroll position: {raw}");
    };
    Ok(Scrolled {
        what: v["what"].as_str().unwrap_or("the page").to_string(),
        top,
        left,
        max_top: v["maxTop"].as_i64().unwrap_or(0),
        max_left: v["maxLeft"].as_i64().unwrap_or(0),
    })
}

/// Find a ref, bring it into view, and report where it is and what is on top of
/// it.
///
/// The coverage check is the point. A ref that resolves to a point something
/// else owns is the overlay case, and it is the difference between a click that
/// does nothing and a click that says why.
pub fn resolve(ref_name: &str) -> Result<String> {
    let index = index_of(ref_name)?;
    let guard = namespace_guard(ref_name, index);
    Ok(format!(
        r##"(() => {{
  {FRAME_OFFSET}
  {SENSITIVE_FIELD}
  const t = {TABLE};
  {guard}
  if (!t) return JSON.stringify({{ gone: 'no page has been read yet' }});
  const el = t[{index}];
  if (!el) return JSON.stringify({{ gone: 'the last read did not name that ref' }});

  el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
  const r = el.getBoundingClientRect();
  if (r.width <= 0 || r.height <= 0) return JSON.stringify({{ gone: 'the element has no size' }});
  const o = offsetOf(el);
  const x = Math.round(r.left + o.x + r.width / 2);
  const y = Math.round(r.top + o.y + r.height / 2);

  // What a click at that point would actually reach. In the top-level document,
  // because that is where the click happens — and an element inside an iframe
  // is reached *through* the iframe, which is not something covering it.
  const top = document.elementFromPoint(x, y);
  const chain = frameChain(el);
  // elementFromPoint reports the host for a point inside its shadow root, so
  // containment has to cross that boundary or every web component's button
  // would be "under" its own component.
  const covered = !(top === el || composedContains(el, top) || (top && composedContains(top, el))
    || chain.includes(top));

  const file = el.tagName.toLowerCase() === 'input' && (el.getAttribute('type') || '').toLowerCase() === 'file';
  return JSON.stringify({{
    x, y, what: describe(el), covered, by: covered ? describe(top) : null, file,
  }});
}})()"##
    ))
}

/// Prepare a form control to be set.
///
/// Checkbox, radio and select controls can be changed directly. Text controls
/// return `replace` instead: the caller follows with real pointer and keyboard
/// input, because controlled inputs and custom contenteditable editors can ignore
/// a `.value` assignment while still making it look successful here.
pub fn form_input(ref_name: &str, value: &Value) -> Result<String> {
    let index = index_of(ref_name)?;
    let guard = namespace_guard(ref_name, index);
    // Serialized as JSON, so a string stays a string and a bool stays a bool —
    // `"false"` is truthy, and would tick a box the model asked to clear. It is
    // also what keeps a value containing quotes from ending the script.
    let literal = serde_json::to_string(value)?;
    Ok(format!(
        r##"(() => {{
  const t = {TABLE};
  {guard}
  if (!t) return JSON.stringify({{ gone: 'no page has been read yet' }});
  const el = t[{index}];
  if (!el) return JSON.stringify({{ gone: 'the last read did not name that ref' }});
  const v = {literal};
  {SENSITIVE_FIELD}
  const secret = sensitiveField(el);

  const tag = el.tagName.toLowerCase();
  const type = (el.getAttribute('type') || '').toLowerCase();
  let set;
  if (tag === 'input' && type === 'file') {{
    // No script can set this one; the caller hands the paths to the browser.
    return JSON.stringify({{ file: true, multiple: el.multiple }});
  }}
  // Inputs with a picker instead of a caret. Keys typed into a date field go
  // into whichever segment the locale puts first, and a range or colour has
  // nowhere for keys to go at all. The value is set through the prototype's
  // own setter, which is what lets a React-controlled input notice it: the
  // framework overrides `value` on the instance to watch for changes, and an
  // assignment through that override is one it has already seen.
  const picked = ['date', 'time', 'month', 'week', 'datetime-local', 'range', 'color'];
  if (tag === 'input' && picked.includes(type)) {{
    const want = String(v);
    const proto = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
    const had = el.value;
    proto.set.call(el, want);
    if (type !== 'range' && el.value !== want) {{
      // A value the input cannot hold clears it. Put back what was there: a
      // refusal is not an edit.
      proto.set.call(el, had);
      const takes = {{
        date: 'YYYY-MM-DD', time: 'HH:MM', month: 'YYYY-MM', week: 'YYYY-Www',
        'datetime-local': 'YYYY-MM-DDTHH:MM', color: '#rrggbb',
      }}[type];
      return JSON.stringify({{ refused: 'the browser rejected ' + (secret ? '(sensitive value not shown)' : JSON.stringify(want))
        + ' for a ' + type + ' input, which takes ' + takes }});
    }}
    set = el.value;
  }} else if (type === 'checkbox' || type === 'radio') {{
    el.checked = Boolean(v);
    set = el.checked ? 'checked' : 'unchecked';
  }} else if (tag === 'select') {{
    const want = String(v);
    const option = [...el.options].find(o =>
      o.value === want || o.label === want || o.text === want);
    if (!option) return JSON.stringify({{
      refused: 'no option matching ' + (secret ? '(sensitive value not shown)' : JSON.stringify(want)) + ' — options are: '
        + [...el.options].map(o => o.text).join(', ').slice(0, 300)
    }});
    el.value = option.value;
    set = option.text;
  }} else if (tag === 'input' || tag === 'textarea' || el.isContentEditable) {{
    return JSON.stringify({{ replace: String(v) }});
  }} else {{
    return JSON.stringify({{ gone: 'the element is not an editable form control' }});
  }}
  el.dispatchEvent(new Event('input', {{ bubbles: true }}));
  el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  return JSON.stringify({{ set: secret ? '(sensitive value not shown)' : set }});
}})()"##
    ))
}

/// The element itself, not a description of it, and the window it lives in.
///
/// The one script here which returns a node rather than JSON: `input.setFiles`
/// wants a protocol handle to the element, and a handle only comes from
/// evaluating to the element. Anything else it could return is a JSON string
/// the caller reads as "gone".
///
/// The window comes along because a ref can be in a same-origin frame, and the
/// protocol resolves a node only in the browsing context whose document owns
/// it: asked in the tab, Firefox answers "no such element" for an element that
/// is plainly there. A frame's `contentWindow` serializes as its context id
/// (see [`cross_frame_at`]), and so does the element's own window.
pub fn node_of(ref_name: &str) -> Result<String> {
    let index = index_of(ref_name)?;
    let guard = namespace_guard(ref_name, index);
    Ok(format!(
        r##"(() => {{
  const t = {TABLE};
  {guard}
  if (!t) return JSON.stringify({{ gone: 'no page has been read yet' }});
  const el = t[{index}];
  if (!el) return JSON.stringify({{ gone: 'the last read did not name that ref' }});
  return [el, el.ownerDocument.defaultView];
}})()"##
    ))
}

/// What [`node_of`] evaluated to: the element's protocol handle and the
/// browsing context that owns it — `None` for either when the page answered
/// with something else, a reason it gave instead.
pub fn parse_node(v: &serde_json::Value) -> Option<(String, Option<String>)> {
    let items = v["value"].as_array().filter(|_| v["type"] == "array")?;
    let shared = items.first()?["sharedId"].as_str()?.to_string();
    Some((shared, items.get(1).and_then(window_context)))
}

/// What a file input holds, by name.
pub fn file_names(ref_name: &str) -> Result<String> {
    let index = index_of(ref_name)?;
    let guard = namespace_guard(ref_name, index);
    Ok(format!(
        r##"(() => {{
  const t = {TABLE};
  {guard}
  const el = t && t[{index}];
  if (!el) return JSON.stringify({{ gone: 'the file input was replaced by the page' }});
  // No events from here: the protocol fires `input` and `change` itself.
  const names = [...(el.files || [])].map(f => f.name);
  return JSON.stringify({{ set: names.length ? names.join(', ') : 'no files' }});
}})()"##
    ))
}

/// Bring a ref into view without touching it.
pub fn scroll_to(ref_name: &str) -> Result<String> {
    let index = index_of(ref_name)?;
    let guard = namespace_guard(ref_name, index);
    Ok(format!(
        r##"(() => {{
  const t = {TABLE};
  {guard}
  if (!t) return JSON.stringify({{ gone: 'no page has been read yet' }});
  const el = t[{index}];
  if (!el) return JSON.stringify({{ gone: 'the last read did not name that ref' }});
  el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
  return JSON.stringify({{ set: 'scrolled it into view' }});
}})()"##
    ))
}

/// Extract the document namespace from a ref without validating its index.
fn namespace_of(ref_name: &str) -> Option<&str> {
    ref_name
        .trim()
        .strip_prefix("ref_")?
        .rsplit_once('_')
        .map(|(namespace, _)| namespace)
}

fn namespace_guard(ref_name: &str, index: usize) -> String {
    let namespace = serde_json::to_string(&namespace_of(ref_name)).expect("namespace is JSON");
    format!(
        "{ACTIVE_ROOT}\n\
         if (globalThis.__bruhRefNamespace && {namespace} !== globalThis.__bruhRefNamespace) return JSON.stringify({{ gone: 'the ref belongs to a different page or tab' }});\n\
         if (t && t[{index}] && !activeRoot(t[{index}])) {{\n\
           t[{index}] = null;\n\
           return JSON.stringify({{ gone: 'the element is no longer in the active page: its node was removed or frame document replaced' }});\n\
         }}"
    )
}

/// `ref_<namespace>_12` → 12; the namespace is checked in the page.
///
/// Refused rather than guessed at: a model that wrote `ref-12` or `12` is told
/// the shape once, instead of acting on whatever index happened to parse.
fn index_of(ref_name: &str) -> Result<usize> {
    match ref_name.trim().strip_prefix("ref_").map(|name| {
        name.rsplit_once('_')
            .map_or(name, |(_, index)| index)
            .parse::<usize>()
    }) {
        Some(Ok(index)) => Ok(index),
        _ => bail!(
            "`{ref_name}` is not a ref — copy the entire `ref_<namespace>_<number>` returned by `read_page`, including its namespace"
        ),
    }
}

/// Where a ref turned out to be.
#[derive(Debug, PartialEq, Eq)]
pub enum Where {
    At {
        x: i64,
        y: i64,
        what: String,
        /// What is on top of it, when something is.
        covered_by: Option<String>,
        /// An `<input type=file>`. A click on it opens a native dialog no
        /// protocol can drive, and the session hangs on it.
        file: bool,
    },
    /// The ref does not point at anything any more.
    Gone(String),
}

pub fn parse_where(raw: &str) -> Result<Where> {
    let v: Value = serde_json::from_str(raw)?;
    if let Some(why) = v.get("gone").and_then(Value::as_str) {
        return Ok(Where::Gone(why.to_string()));
    }
    let (Some(x), Some(y)) = (v["x"].as_i64(), v["y"].as_i64()) else {
        bail!("the page answered without a position: {raw}");
    };
    Ok(Where::At {
        x,
        y,
        what: v["what"].as_str().unwrap_or_default().to_string(),
        covered_by: match v["covered"].as_bool() {
            Some(true) => Some(v["by"].as_str().unwrap_or("something").to_string()),
            _ => None,
        },
        file: v["file"].as_bool().unwrap_or(false),
    })
}

/// The shared deduplication representation for explicit snapshot pages and
/// automatic action lists. Cursor/footer presentation is not element content.
pub fn element_content(raw: &str) -> Result<String> {
    let value: Value = serde_json::from_str(raw)?;
    if let Some(why) = value["refused"].as_str() {
        bail!("{why}");
    }
    let lines: Vec<&str> = value["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    Ok(serde_json::to_string(&(
        lines,
        value["blocked"].as_u64().unwrap_or(0),
        value["more"].as_u64().unwrap_or(0),
    ))?)
}

/// A read as code receives it (`docs/specs/browser.md#what-code-receives`):
/// every listed line, whether more remain and the cursor to them. Call after
/// [`parse_read`], which refuses the same answer when it is a refusal or its
/// pagination does not add up.
pub fn read_code(raw: &str) -> Result<Value> {
    let v: Value = serde_json::from_str(raw)?;
    let (lines, more) = listed_lines(raw)?;
    let mut code = serde_json::json!({
        "elements": lines,
        "truncated": v["truncated"].as_bool().unwrap_or(more > 0),
        "next_cursor": v.get("next_cursor").cloned().unwrap_or(Value::Null),
    });
    let blocked = v["blocked"].as_u64().unwrap_or(0);
    if blocked > 0 {
        code["blocked_frames"] = serde_json::json!(blocked);
    }
    Ok(code)
}

/// The lines a read listed, and how many it left out.
pub fn listed_lines(raw: &str) -> Result<(Vec<String>, u64)> {
    let v: Value = serde_json::from_str(raw)?;
    if let Some(why) = v["refused"].as_str() {
        bail!("{why}");
    }
    let lines = v["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    Ok((lines, v["more"].as_u64().unwrap_or(0)))
}

/// The lines a read produced, as the model sees them.
pub fn parse_read(raw: &str, scope: Scope) -> Result<String> {
    let v: Value = serde_json::from_str(raw)?;
    if let Some(why) = v["refused"].as_str() {
        bail!("{why}");
    }
    let lines: Vec<&str> = v["lines"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let blocked = v["blocked"].as_u64().unwrap_or(0);
    let more = v["more"].as_u64().unwrap_or(0);

    let mut out = if lines.is_empty() {
        match scope {
            Scope::Page => "nothing to act on anywhere in this page".to_string(),
            Scope::Viewport => {
                "nothing to act on in the viewport — `read_page` covers the whole page".to_string()
            }
            Scope::Focused => "nothing to act on in the focused scope".to_string(),
        }
    } else {
        lines.join("\n")
    };
    if v.get("next_cursor").is_some() {
        let truncated = v["truncated"].as_bool().ok_or_else(|| {
            anyhow::anyhow!("the page returned pagination without truncated metadata")
        })?;
        if truncated != (more > 0)
            || (truncated && v["next_cursor"].as_str().is_none_or(str::is_empty))
            || (!truncated && !v["next_cursor"].is_null())
        {
            bail!("the page returned inconsistent pagination metadata");
        }
        let cursor = serde_json::to_string(&v["next_cursor"])?;
        if truncated {
            out.push_str(&format!(
                "\n\n[{more} more not listed; truncated: true; next_cursor: {cursor} — read_page with cursor to continue]"
            ));
        } else {
            out.push_str("\n\n[truncated: false; next_cursor: null]");
        }
    } else if more > 0 {
        out.push_str(&format!(
            "\n\n[{more} more not listed — read_page starts a paginated full read; use root_ref or filter to narrow it]"
        ));
    }
    // Not an error, and not silence either: a cross-origin frame's elements
    // cannot be given refs from the page, and coordinates still work inside
    // it — as do `text` and `scroll`, which follow it into its own context.
    if blocked > 0 {
        out.push_str(&format!(
            "\n\n[{blocked} cross-origin frame(s) not listed — `text` reads them; click by coordinate there]"
        ));
    }
    Ok(out)
}

/// Inspect a ref targeted by a secret handle before prompting: verify it
/// exists, is an editable text control (never file/select/checkbox/radio/picker),
/// and return `el.ownerDocument.location.origin`.
pub fn secret_target_origin(ref_name: &str) -> Result<String> {
    let index = index_of(ref_name)?;
    let guard = namespace_guard(ref_name, index);
    Ok(format!(
        r##"(() => {{
  const t = {TABLE};
  {guard}
  if (!t) return JSON.stringify({{ gone: 'no page has been read yet' }});
  const el = t[{index}];
  if (!el) return JSON.stringify({{ gone: 'the last read did not name that ref' }});
  const tag = el.tagName.toLowerCase();
  const type = (el.getAttribute('type') || '').toLowerCase();
  const nonText = ['file', 'checkbox', 'radio', 'date', 'time', 'month', 'week',
    'datetime-local', 'range', 'color', 'submit', 'button', 'reset', 'image', 'hidden'];
  if (tag === 'select' || (tag === 'input' && nonText.includes(type))
      || (tag !== 'input' && tag !== 'textarea' && !el.isContentEditable)) {{
    const kind = tag === 'select' ? 'select' : (tag === 'input' ? (type || 'input') : tag);
    return JSON.stringify({{ refused: 'refusing secret injection into non-text control (' + kind + ')' }});
  }}
  const origin = (el.ownerDocument && el.ownerDocument.location && el.ownerDocument.location.origin) || '';
  return JSON.stringify({{ origin }});
}})()"##
    ))
}

pub fn parse_secret_target_origin(raw: &str) -> Result<String> {
    let v: Value = serde_json::from_str(raw)?;
    if let Some(why) = v.get("gone").and_then(Value::as_str) {
        bail!("{why} — `read_page` again for fresh refs");
    }
    if let Some(why) = v.get("refused").and_then(Value::as_str) {
        bail!("{why}");
    }
    v["origin"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("the page did not return a target origin"))
}

/// How an edit treats the text control's native caret and selection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TextSelection {
    All,
    End,
    Preserve,
}

/// Marks `el` in `__bruhInjectedSecrets` on both the current realm's
/// `globalThis` and `el`'s `defaultView` when it differs from `window`.
pub const MARK_SECRET_BODY: &str = r#"(globalThis.__bruhInjectedSecrets ||= new WeakSet()).add(el);
  try {
    const view = el.ownerDocument && el.ownerDocument.defaultView;
    if (view && view !== window) (view.__bruhInjectedSecrets ||= new WeakSet()).add(el);
  } catch (e) {}"#;

/// Focus a text control without clicking it, and put the selection where the
/// following keyboard input expects it.
///
/// Click-to-focus is observably wrong for custom editors which replace their DOM
/// in a click handler. This mirrors Playwright's fill path: establish selection
/// in the page, then send browser input.
pub fn focus_text(ref_name: &str, selection: TextSelection) -> Result<String> {
    focus_text_inner(ref_name, selection, false)
}

pub fn focus_secret_text(ref_name: &str, selection: TextSelection) -> Result<String> {
    focus_text_inner(ref_name, selection, true)
}

fn focus_text_inner(ref_name: &str, selection: TextSelection, mark_secret: bool) -> Result<String> {
    let index = index_of(ref_name)?;
    let guard = namespace_guard(ref_name, index);
    // Unreferenced typing belongs to the existing native focus. Refocusing or
    // collapsing a range here would undo Ctrl+A, a triple click or a caret move.
    let focus = if selection == TextSelection::Preserve {
        ""
    } else {
        "el.focus();"
    };
    let mark_secret = if mark_secret {
        format!("\n  {MARK_SECRET_BODY}")
    } else {
        String::new()
    };
    let select = match selection {
        TextSelection::All => {
            r#"
  if (tag === 'input' || tag === 'textarea') el.select();
  else {
    const range = el.ownerDocument.createRange();
    range.selectNodeContents(el);
    const selection = el.ownerDocument.defaultView.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
  }"#
        }
        TextSelection::End => {
            r#"
  if (tag === 'input' || tag === 'textarea') {
    try { el.setSelectionRange(el.value.length, el.value.length); } catch (e) {}
  } else {
    const range = el.ownerDocument.createRange();
    range.selectNodeContents(el);
    range.collapse(false);
    const selection = el.ownerDocument.defaultView.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
  }"#
        }
        TextSelection::Preserve => "",
    };
    Ok(format!(
        r##"(() => {{
  const t = {TABLE};
  {guard}
  const el = t && t[{index}];
  if (!el) return JSON.stringify({{ gone: 'the last read did not name that ref' }});
  const tag = el.tagName.toLowerCase();
  if (tag !== 'input' && tag !== 'textarea' && !el.isContentEditable)
    return JSON.stringify({{ gone: 'the element is not a text control' }});

  const read = () => {{
    const raw = el.isContentEditable ? (el.innerText || el.textContent || '') : el.value;
    const norm = String(raw).replace(/\r\n/g, '\n');
    return el.isContentEditable ? norm.replace(/\u00a0/g, ' ').trim() : norm;
  }};
  const singleLine = tag === 'input';
  {focus}
  // Asked of the element's own root: from the document's view the active
  // element inside a shadow root is the host, not the control.
  if (el.getRootNode().activeElement !== el && el.ownerDocument.activeElement !== el)
    return JSON.stringify({{ gone: 'the element refused focus' }});
  {mark_secret}
  {select}
  return JSON.stringify({{ value: read(), singleLine }});
}})()"##
    ))
}

/// Read back a text control without dispatching events or moving focus.
/// Native text inputs send `change` when they are committed on blur, not here.
pub fn text_value(ref_name: &str) -> Result<String> {
    let index = index_of(ref_name)?;
    let guard = namespace_guard(ref_name, index);
    Ok(format!(
        r##"(() => {{
  const t = {TABLE};
  {guard}
  const el = t && t[{index}];
  if (!el) return JSON.stringify({{ gone: 'the edited element was replaced by the page' }});
  const raw = el.isContentEditable ? (el.innerText || el.textContent || '') : el.value;
  const norm = String(raw).replace(/\r\n/g, '\n');
  const value = el.isContentEditable ? norm.replace(/\u00a0/g, ' ').trim() : norm;
  {SENSITIVE_FIELD}
  const secret = sensitiveField(el);
  return JSON.stringify({{ value, secret, contentEditable: !!el.isContentEditable }});
}})()"##
    ))
}

pub fn parse_text_value(raw: &str) -> Result<String> {
    let v: Value = serde_json::from_str(raw)?;
    if let Some(why) = v.get("gone").and_then(Value::as_str) {
        bail!("{why} — `read_page` again for fresh refs");
    }
    v["value"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("the page did not return the text control's value"))
}

/// What a text control holds after an edit, and whether anyone should see it.
pub struct Readback {
    pub value: String,
    /// A password field. The value is compared, never printed: the result goes
    /// into a transcript and a session file.
    pub secret: bool,
    /// `contenteditable` elements normalize NBSP and trailing `<br>` whitespace
    /// in `innerText`, so the caller must apply the same normalization before
    /// comparing against the requested text.
    pub content_editable: bool,
}

pub fn parse_readback(raw: &str) -> Result<Readback> {
    let value = parse_text_value(raw)?;
    let v: Value = serde_json::from_str(raw)?;
    Ok(Readback {
        value,
        secret: v["secret"].as_bool().unwrap_or(false),
        content_editable: v["contentEditable"].as_bool().unwrap_or(false),
    })
}

/// A focused text control: what it holds, and whether it can hold a newline.
pub struct Focused {
    pub value: String,
    /// An `<input>`. Enter there submits the form around it instead of
    /// breaking the line, and the newline itself is dropped.
    pub single_line: bool,
}

pub fn parse_focus(raw: &str) -> Result<Focused> {
    let value = parse_text_value(raw)?;
    let v: Value = serde_json::from_str(raw)?;
    Ok(Focused {
        value,
        single_line: v["singleLine"].as_bool().unwrap_or(false),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum FormInput {
    Set(String),
    Replace(String),
    /// An `<input type=file>`, and whether it takes more than one.
    File {
        multiple: bool,
    },
}

/// Whether a form control was set directly or needs real keyboard input.
pub fn parse_form_input(raw: &str) -> Result<FormInput> {
    let v: Value = serde_json::from_str(raw)?;
    if let Some(why) = v.get("gone").and_then(Value::as_str) {
        bail!("{why} — `read_page` again for fresh refs");
    }
    // The element is fine; the value is not. Re-reading the page would not
    // help, so the advice about refs stays off this one.
    if let Some(why) = v.get("refused").and_then(Value::as_str) {
        bail!("{why}");
    }
    if let Some(text) = v.get("replace").and_then(Value::as_str) {
        return Ok(FormInput::Replace(text.to_string()));
    }
    if v.get("file").and_then(Value::as_bool) == Some(true) {
        return Ok(FormInput::File {
            multiple: v["multiple"].as_bool().unwrap_or(false),
        });
    }
    Ok(FormInput::Set(
        v["set"].as_str().unwrap_or("done").to_string(),
    ))
}

/// What a setter reported, or why it could not.
pub fn parse_set(raw: &str) -> Result<String> {
    let v: Value = serde_json::from_str(raw)?;
    if let Some(why) = v.get("gone").and_then(Value::as_str) {
        bail!("{why} — `read_page` again for fresh refs");
    }
    Ok(v["set"].as_str().unwrap_or("done").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_ref_name_is_parsed_or_refused_with_the_shape() {
        assert_eq!(index_of("ref_0").unwrap(), 0);
        assert_eq!(index_of("ref_12").unwrap(), 12);
        assert_eq!(index_of("  ref_7 ").unwrap(), 7);
        for bad in ["12", "ref-12", "ref_", "ref_x", "", "ref_-1", "ref_1.5"] {
            let err = index_of(bad).unwrap_err().to_string();
            assert!(
                err.contains("ref_<namespace>_<number>") && err.contains("copy the entire"),
                "{bad}: {err}"
            );
        }
    }

    /// The scripts are built by formatting. What is worth asserting is that the
    /// pieces reached them: a selector that lost its quotes or an index in the
    /// wrong place is a runtime error inside a page, where nobody is watching.
    #[test]
    fn the_read_script_carries_the_selector_the_filter_and_the_frames() {
        let visible = read_page(Scope::Viewport, MAX_ELEMENTS);
        assert!(
            visible.contains("[role=button]"),
            "the selector went missing"
        );
        assert!(visible.contains("const all = continuation ? continuation.all : false"));
        // The table persists, so a ref keeps its number between reads.
        assert!(
            visible.contains("const refs = globalThis.__bruhRefs"),
            "{visible}"
        );
        assert!(
            visible.contains("refs.indexOf(el)"),
            "refs are re-indexed per read"
        );
        // Same-origin frames are read, cross-origin ones are counted.
        assert!(visible.contains("contentDocument"));
        assert!(visible.contains("blocked++"));
        // And a rect inside a frame is translated into clickable coordinates.
        assert!(visible.contains("offsetOf(el)"));
        assert!(
            read_page(Scope::Page, MAX_ELEMENTS)
                .contains("const all = continuation ? continuation.all : true")
        );
        // On screen first, so the cap trims what is furthest from attention.
        assert!(visible.contains("here.concat(elsewhere)"), "{visible}");
    }

    #[test]
    fn the_resolve_script_addresses_its_ref_and_checks_what_is_on_top() {
        let script = resolve("ref_4").unwrap();
        assert!(script.contains("t[4]"), "{script}");
        assert!(script.contains("elementFromPoint"), "no coverage check");
        assert!(script.contains("scrollIntoView"));
        // An element reached *through* an iframe is not covered by that iframe.
        assert!(script.contains("chain.includes(top)"));
    }

    #[test]
    fn snapshots_keep_their_order_and_observe_dom_changes_without_replacing_action_lists() {
        let explicit = read_snapshot(&Read {
            scope: Scope::Focused,
            root_ref: None,
            cursor: None,
            max_items: 17,
        })
        .unwrap();
        for fragment in [
            "const snapshot = true",
            "start + 17",
            "s.lines.slice(start, end)",
            "MutationObserver",
            "o.takeRecords()",
            "s.elements.some(el => !el.isConnected)",
            "const focused = !continuation && true",
            "active.shadowRoot.activeElement",
            "active.contentDocument.activeElement",
        ] {
            assert!(explicit.contains(fragment), "no {fragment}");
        }
        assert!(read_page(Scope::Page, MAX_TAGGING_ALONG).contains("const snapshot = false"));
        assert!(
            !explicit.contains("refs.length >"),
            "ref numbers must never be recycled"
        );
        assert!(
            !explicit.contains("found.length >="),
            "pagination must reach the entire page"
        );
        let rooted = read_snapshot(&Read {
            scope: Scope::Page,
            root_ref: Some("ref_document_7".into()),
            cursor: None,
            max_items: 1,
        })
        .unwrap();
        assert!(rooted.contains("const rootIndex = 7"));
        assert!(rooted.contains("root_ref is missing or stale"));
    }

    #[test]
    fn namespaces_are_checked_by_every_ref_resolver() {
        let reference = "ref_document_7";
        assert_eq!(index_of(reference).unwrap(), 7);
        for script in [
            resolve(reference).unwrap(),
            form_input(reference, &json!(true)).unwrap(),
            node_of(reference).unwrap(),
            file_names(reference).unwrap(),
            scroll_to(reference).unwrap(),
            focus_text(reference, TextSelection::All).unwrap(),
            text_value(reference).unwrap(),
        ] {
            assert!(
                script.contains("\"document\" !== globalThis.__bruhRefNamespace"),
                "{script}"
            );
            assert!(
                script.contains("the ref belongs to a different page or tab"),
                "{script}"
            );
        }
    }

    #[test]
    fn a_cursor_is_actionable_and_bad_snapshot_answers_are_errors() {
        let out = parse_read(
            &json!({ "lines": ["button [ref_a_0]"], "more": 12, "truncated":true, "next_cursor": "snapshot:1" })
                .to_string(),
            Scope::Page,
        )
        .unwrap();
        assert!(out.contains("next_cursor: \"snapshot:1\""), "{out}");
        assert!(out.contains("read_page with cursor"), "{out}");
        assert!(out.contains("truncated: true"), "{out}");
        let last = parse_read(
            &json!({"lines":[],"more":0,"truncated":false,"next_cursor":null}).to_string(),
            Scope::Page,
        )
        .unwrap();
        assert!(
            last.contains("truncated: false; next_cursor: null"),
            "{last}"
        );
        for invalid in [
            json!({"lines":[],"more":0,"next_cursor":null}),
            json!({"lines":[],"more":0,"truncated":true,"next_cursor":null}),
            json!({"lines":[],"more":1,"truncated":true,"next_cursor":null}),
            json!({"lines":[],"more":0,"truncated":false,"next_cursor":"unexpected"}),
        ] {
            assert!(
                parse_read(&invalid.to_string(), Scope::Page).is_err(),
                "accepted {invalid}"
            );
        }
        let error = parse_read(
            &json!({"refused":"stale cursor — start a fresh read"}).to_string(),
            Scope::Page,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("stale cursor") && error.contains("fresh"));
    }

    #[test]
    fn a_value_reaches_the_page_as_the_type_it_was() {
        // `"false"` is truthy, and would tick a box the model asked to clear.
        assert!(
            form_input("ref_1", &json!(false))
                .unwrap()
                .contains("const v = false")
        );
        assert!(
            form_input("ref_1", &json!(42))
                .unwrap()
                .contains("const v = 42")
        );
        assert!(
            form_input("ref_1", &json!("hello"))
                .unwrap()
                .contains(r#"const v = "hello""#)
        );
    }

    /// A value is page-controlled text going into a script. JSON encoding is
    /// what keeps a quote in it from becoming code.
    #[test]
    fn a_value_containing_quotes_cannot_end_the_script() {
        let tricky = form_input("ref_1", &json!(r#"a" + alert(1) + "b"#)).unwrap();
        assert!(
            tricky.contains(r#"const v = "a\" + alert(1) + \"b""#),
            "{tricky}"
        );
    }

    #[test]
    fn form_input_directly_changes_discrete_controls_but_not_text() {
        let script = form_input("ref_2", &json!("x")).unwrap();
        assert!(script.contains("new Event('input'"), "{script}");
        assert!(script.contains("new Event('change'"), "{script}");
        assert!(script.contains("el.isContentEditable"), "{script}");
        assert!(script.contains("replace: String(v)"), "{script}");
        assert!(!script.contains("el.value = String(v)"), "{script}");
    }

    #[test]
    fn a_text_control_requests_real_keyboard_input() {
        assert_eq!(
            parse_form_input(r#"{"replace":"Martin"}"#).unwrap(),
            FormInput::Replace("Martin".into())
        );
        assert_eq!(
            parse_form_input(r#"{"set":"checked"}"#).unwrap(),
            FormInput::Set("checked".into())
        );
    }

    #[test]
    fn focusing_text_does_not_click_and_selects_in_the_page() {
        let replace = focus_text("ref_3", TextSelection::All).unwrap();
        assert!(replace.contains("t && t[3]"), "{replace}");
        assert!(replace.contains("el.focus()"), "{replace}");
        assert!(
            replace.contains("range.selectNodeContents(el)"),
            "{replace}"
        );
        assert!(!replace.contains("el.click()"), "{replace}");
        assert!(
            focus_text("ref_3", TextSelection::End)
                .unwrap()
                .contains("range.collapse(false)")
        );
    }

    #[test]
    fn native_typing_does_not_refocus_or_change_selection() {
        let script = focus_text("ref_3", TextSelection::Preserve).unwrap();
        assert!(script.contains("activeElement !== el"), "{script}");
        for changed in [
            "el.focus()",
            "el.select()",
            "setSelectionRange",
            "getSelection",
        ] {
            assert!(!script.contains(changed), "{script}");
        }
    }

    #[test]
    fn text_readback_does_not_synthesize_events_or_move_focus() {
        let script = text_value("ref_3").unwrap();
        for mutation in ["dispatchEvent", "el.focus()", "el.blur()", "el.select()"] {
            assert!(!script.contains(mutation), "{script}");
        }
        assert!(
            script.contains("el.isContentEditable ? norm.replace"),
            "{script}"
        );
        assert!(
            script.contains("contentEditable: !!el.isContentEditable"),
            "{script}"
        );
    }

    #[test]
    fn text_readback_is_exact_and_refuses_a_missing_value() {
        assert_eq!(parse_text_value(r#"{"value":"Martin"}"#).unwrap(), "Martin");
        assert_eq!(
            parse_text_value(r#"{"value":" foo \n"}"#).unwrap(),
            " foo \n"
        );
        assert!(parse_text_value(r#"{"gone":"replaced"}"#).is_err());
        assert!(parse_text_value(r#"{"set":"not a value"}"#).is_err());
    }

    /// Whether the control can hold a newline at all has to cross with the
    /// value: Enter in an `<input>` submits the form instead of breaking a line.
    #[test]
    fn focus_reports_whether_the_control_is_single_line() {
        assert!(
            focus_text("ref_3", TextSelection::All)
                .unwrap()
                .contains("singleLine")
        );
        let one = parse_focus(r#"{"value":"a","singleLine":true}"#).unwrap();
        assert_eq!(one.value, "a");
        assert!(one.single_line);
        let many = parse_focus(r#"{"value":"a","singleLine":false}"#).unwrap();
        assert!(!many.single_line);
        // An older page global, or a reply without the flag: multi-line is the
        // assumption that types the text rather than refusing it.
        assert!(!parse_focus(r#"{"value":"a"}"#).unwrap().single_line);
        assert!(parse_focus(r#"{"gone":"replaced"}"#).is_err());
    }

    #[test]
    fn a_resolved_position_is_read_back() {
        let at =
            parse_where(r#"{"x":100,"y":200,"what":"button \"Go\"","covered":false,"by":null}"#)
                .unwrap();
        assert_eq!(
            at,
            Where::At {
                x: 100,
                y: 200,
                what: "button \"Go\"".into(),
                covered_by: None,
                file: false,
            }
        );
    }

    /// The case worth having: the element is there, and something is over it.
    #[test]
    fn a_covered_element_says_what_covers_it() {
        let at = parse_where(
            r#"{"x":1,"y":2,"what":"button \"Go\"","covered":true,"by":"div#veil \"cookies\""}"#,
        )
        .unwrap();
        match at {
            Where::At { covered_by, .. } => {
                assert_eq!(covered_by.as_deref(), Some("div#veil \"cookies\""));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_stale_ref_comes_back_as_gone_with_the_reason() {
        assert_eq!(
            parse_where(r#"{"gone":"the element is no longer in the page"}"#).unwrap(),
            Where::Gone("the element is no longer in the page".into())
        );
        let err = parse_set(r#"{"gone":"no page has been read yet"}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("again for fresh refs"), "{err}");
    }

    #[test]
    fn element_content_ignores_pagination_metadata_but_keeps_list_changes() {
        let automatic = json!({"lines": ["button [ref_page_0]"], "blocked": 0});
        let explicit = json!({"lines": ["button [ref_page_0]"], "blocked": 0,
            "more": 0, "truncated": false, "next_cursor": null});
        assert_eq!(
            element_content(&automatic.to_string()).unwrap(),
            element_content(&explicit.to_string()).unwrap()
        );
        let mut changed = explicit;
        changed["lines"] = json!(["button [ref_page_1]"]);
        assert_ne!(
            element_content(&automatic.to_string()).unwrap(),
            element_content(&changed.to_string()).unwrap()
        );
    }

    #[test]
    fn a_read_renders_its_lines_and_says_when_it_is_capped() {
        let few = json!({ "lines": ["link \"Docs\" [ref_0]", "button \"Go\" [ref_1]"] });
        assert_eq!(
            parse_read(&few.to_string(), Scope::Page).unwrap(),
            "link \"Docs\" [ref_0]\nbutton \"Go\" [ref_1]"
        );

        // The page says how many it left out, so the model knows to ask.
        let out = parse_read(
            &json!({ "lines": ["button [ref_0]"], "more": 41 }).to_string(),
            Scope::Page,
        )
        .unwrap();
        assert!(out.contains("41 more not listed"), "{out}");
    }

    /// An empty viewport is a different problem from an empty page, and the
    /// difference is what the model should do next.
    #[test]
    fn an_empty_read_says_which_kind_of_empty() {
        let empty = json!({ "lines": [] }).to_string();
        assert!(
            parse_read(&empty, Scope::Viewport)
                .unwrap()
                .contains("whole page")
        );
        assert!(
            parse_read(&empty, Scope::Page)
                .unwrap()
                .contains("anywhere in this page")
        );
    }

    /// A page whose controls are all in a cross-origin frame reads as empty.
    /// Saying so is the difference between "there is nothing here" and "look
    /// with coordinates".
    #[test]
    fn unreadable_frames_are_reported_rather_than_looking_like_an_empty_page() {
        let out = parse_read(
            &json!({ "lines": [], "blocked": 2 }).to_string(),
            Scope::Page,
        )
        .unwrap();
        assert!(out.contains("2 cross-origin frame(s)"), "{out}");
        assert!(out.contains("coordinate"), "{out}");
    }
}
#[cfg(test)]
mod scroll_script_tests {
    use super::*;

    #[test]
    fn scroll_by_says_where_and_how_much() {
        let script = scroll_by(10, 20, 0, 500);
        assert!(script.contains("scrollerAt(10, 20)"), "{script}");
        assert!(
            script.contains("left: 0, top: 500, behavior: 'instant'"),
            "{script}"
        );
        let state = scroll_state(10, 20);
        assert!(state.contains("scrollerAt(10, 20)"), "{state}");
        assert!(!state.contains("scrollBy("), "{state}");
    }

    #[test]
    fn a_scroller_reports_where_it_stands_and_how_far_it_goes() {
        let s = parse_scrolled(r#"{"what":"div#list","top":90,"left":0,"maxTop":900,"maxLeft":0}"#)
            .unwrap();
        assert_eq!(s.what, "div#list");
        assert_eq!((s.top, s.max_top), (90, 900));
        assert!(parse_scrolled(r#"{"what":"the page"}"#).is_err());
    }

    /// The read walks the composed tree, so a component's controls are listed
    /// where the component is; and it never uses a document-wide query, which
    /// stops at every shadow root.
    #[test]
    fn the_read_walks_into_shadow_roots() {
        let script = read_page(Scope::Page, MAX_ELEMENTS);
        assert!(
            script.contains("if (el.shadowRoot) walk(el.shadowRoot, depth)"),
            "{script}"
        );
        assert!(script.contains("el.matches("), "{script}");
        // Names come from the accessibility tree's order of preference.
        for step in [
            "aria-labelledby",
            "aria-label",
            "e.labels",
            "'alt'",
            "placeholder",
            "svg > title",
        ] {
            assert!(script.contains(step), "no {step} in the name computation");
        }
        // A password's contents never reach the list.
        assert!(script.contains("sensitiveField(el)"), "{script}");
        assert!(script.contains("'(filled)'"), "{script}");
    }

    /// A ref to a file input is told apart at resolution, before any click.
    #[test]
    fn a_resolved_file_input_is_marked() {
        let at =
            parse_where(r#"{"x":1,"y":2,"what":"input#f","covered":false,"by":null,"file":true}"#)
                .unwrap();
        assert!(matches!(at, Where::At { file: true, .. }));
        // An older answer without the flag is an ordinary element.
        let at = parse_where(r#"{"x":1,"y":2,"what":"a","covered":false,"by":null}"#).unwrap();
        assert!(matches!(at, Where::At { file: false, .. }));
    }

    #[test]
    fn a_form_input_answer_tells_files_and_refusals_apart() {
        assert_eq!(
            parse_form_input(r#"{"file":true,"multiple":true}"#).unwrap(),
            FormInput::File { multiple: true }
        );
        let refused =
            parse_form_input(r#"{"refused":"no option matching \"x\" — options are: a, b"}"#)
                .unwrap_err()
                .to_string();
        assert!(refused.contains("options are: a, b"), "{refused}");
        // The element is fine, so the advice about stale refs stays off it.
        assert!(!refused.contains("read_page"), "{refused}");
        let gone = parse_form_input(r#"{"gone":"replaced"}"#)
            .unwrap_err()
            .to_string();
        assert!(gone.contains("read_page"), "{gone}");
    }

    #[test]
    fn payment_detection_is_shared_by_listing_and_readback() {
        let listing = read_page(Scope::Page, 100);
        let readback = text_value("ref_0").unwrap();
        for script in [&listing, &readback] {
            assert!(script.contains(SENSITIVE_FIELD));
            assert!(script.contains("sensitiveField(el)"));
            assert!(script.contains("token.startsWith('cc-')"));
            assert!(script.contains("PAYMENT.test(form)"));
        }
    }

    #[test]
    fn a_readback_says_when_it_is_a_secret() {
        let r = parse_readback(r#"{"value":"hunter2","secret":true}"#).unwrap();
        assert!(r.secret);
        assert!(!r.content_editable);
        assert_eq!(r.value, "hunter2");
        assert!(!parse_readback(r#"{"value":"x"}"#).unwrap().secret);
        assert!(
            parse_readback(r#"{"value":"x","contentEditable":true}"#)
                .unwrap()
                .content_editable
        );
    }

    /// The shape Firefox gives a `contentWindow`: a window remote value whose
    /// value is the child browsing context.
    #[test]
    fn a_cross_origin_frame_under_a_point_is_its_context_and_the_translated_point() {
        let v = serde_json::json!({ "type": "array", "value": [
            { "type": "window", "value": { "context": "c-2" } },
            { "type": "number", "value": 632 },
            { "type": "number", "value": 391.6 },
            { "type": "string", "value": "http://localhost:8000" },
        ]});
        assert_eq!(
            parse_frame_at(&v),
            FrameAt::Frame {
                frame: Frame {
                    context: "c-2".into(),
                    label: "http://localhost:8000".into()
                },
                x: 632,
                y: 392,
            }
        );
        assert_eq!(
            parse_frame_at(&serde_json::json!({ "type": "null" })),
            FrameAt::Here
        );
        // A window serialized without a context cannot be followed, and that
        // is not the same as there being no frame.
        let blind = serde_json::json!({ "type": "array", "value": [
            { "type": "object", "value": [] },
            { "type": "number", "value": 1 },
            { "type": "number", "value": 2 },
            { "type": "string", "value": "https://x.example" },
        ]});
        assert_eq!(
            parse_frame_at(&blind),
            FrameAt::Unaddressable("https://x.example".into())
        );
    }

    #[test]
    fn every_cross_origin_frame_is_listed_or_named_as_unaddressable() {
        let v = serde_json::json!({ "type": "array", "value": [
            { "type": "array", "value": [
                { "type": "window", "value": { "context": "c-2" } },
                { "type": "string", "value": "https://a.example" },
            ]},
            { "type": "array", "value": [
                { "type": "undefined" },
                { "type": "string", "value": "data:" },
            ]},
        ]});
        assert_eq!(
            parse_frames(&v),
            vec![
                Ok(Frame {
                    context: "c-2".into(),
                    label: "https://a.example".into()
                }),
                Err("data:".into()),
            ]
        );
        assert!(parse_frames(&serde_json::json!({ "type": "null" })).is_empty());
    }

    #[test]
    fn the_frame_scripts_stop_at_unreadable_frames_and_translate_past_the_border() {
        let at = cross_frame_at(10, 20);
        assert!(at.contains("crossFrameAt(10, 20)"), "{at}");
        assert!(at.contains("el.contentWindow"), "{at}");
        assert!(at.contains("clientLeft"), "{at}");
        assert!(at.contains("paddingTop"), "{at}");
        let all = cross_frames();
        assert!(all.contains("crossFrames()"), "{all}");
        assert!(
            all.contains(&format!("out.length >= {MAX_FRAMES}")),
            "{all}"
        );
    }

    #[test]
    fn a_node_comes_back_with_the_context_that_owns_it() {
        let node = |id: &str| serde_json::json!({ "type": "node", "sharedId": id, "value": {} });
        let v = serde_json::json!({ "type": "array", "value": [
            node("n-1"),
            { "type": "window", "value": { "context": "frame-2" } },
        ]});
        assert_eq!(
            parse_node(&v),
            Some(("n-1".to_string(), Some("frame-2".to_string())))
        );
        // A window the browser would not name leaves the caller's context.
        let v = serde_json::json!({ "type": "array", "value": [node("n-1"), { "type": "null" }] });
        assert_eq!(parse_node(&v), Some(("n-1".to_string(), None)));
        // A reason instead of the element.
        let gone = serde_json::json!({ "type": "string", "value": "{\"gone\":\"x\"}" });
        assert_eq!(parse_node(&gone), None);
        assert!(
            node_of("ref_0")
                .unwrap()
                .contains("el.ownerDocument.defaultView")
        );
    }

    #[test]
    fn the_pointer_probe_listens_for_trusted_moves_and_is_taken_down() {
        assert!(POINTER_PROBE.contains("e.isTrusted"));
        assert!(POINTER_PROBE.contains("addEventListener(type, hear, true)"));
        assert!(POINTER_HEARD.contains("probe.heard = false"));
        assert!(POINTER_PROBE.contains("removeEventListener(type, hear, true)"));
        assert!(POINTER_PROBE_END.contains("probe.stop()"));
    }

    #[test]
    fn a_scroller_in_a_frame_is_named_by_the_frame() {
        assert_eq!(in_frame("the page", "https://x"), "the frame (https://x)");
        assert_eq!(
            in_frame("div#list", "https://x"),
            "div#list in the frame (https://x)"
        );
    }

    #[test]
    fn the_page_text_reaches_into_components_and_frames() {
        let script = page_text();
        assert!(script.contains("shadowRoot"), "{script}");
        assert!(script.contains("contentDocument"), "{script}");
        assert!(script.contains("[in <"), "{script}");
    }

    #[test]
    fn secret_target_origin_validates_control_types_and_focus_secret_marks_weakset() {
        let origin_script = secret_target_origin("ref_doc_2").unwrap();
        assert!(
            origin_script.contains("el.ownerDocument.location.origin"),
            "{origin_script}"
        );
        assert!(
            origin_script.contains("non-text control"),
            "{origin_script}"
        );

        assert_eq!(
            parse_secret_target_origin(r#"{"origin":"https://github.com"}"#).unwrap(),
            "https://github.com"
        );
        let err = parse_secret_target_origin(
            r#"{"refused":"refusing secret injection into non-text control (select)"}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("non-text control (select)"), "{err}");
        let gone = parse_secret_target_origin(r#"{"gone":"missing"}"#)
            .unwrap_err()
            .to_string();
        assert!(gone.contains("read_page"), "{gone}");

        let normal_focus = focus_text("ref_doc_2", TextSelection::All).unwrap();
        assert!(
            !normal_focus.contains("__bruhInjectedSecrets"),
            "{normal_focus}"
        );

        let secret_focus = focus_secret_text("ref_doc_2", TextSelection::All).unwrap();
        assert!(
            secret_focus.contains("globalThis.__bruhInjectedSecrets ||= new WeakSet()).add(el)"),
            "{secret_focus}"
        );
        assert!(SENSITIVE_FIELD.contains("globalThis.__bruhInjectedSecrets.has(el)"));
    }
}

#[cfg(test)]
mod hidden_frame_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reachable_windows_and_inner_screen_parse_from_remote_values() {
        let windows = json!({"type":"array","value":[
            {"type":"window","value":{"context":"frame-a"}},
            {"type":"object","value":[]},
            {"type":"window","value":{"context":"frame-b"}}
        ]});
        assert_eq!(parse_windows(&windows), ["frame-a", "frame-b"]);

        let screen = json!({"type":"array","value":[
            {"type":"number","value":512.5},{"type":"number","value":300},
            {"type":"number","value":300},{"type":"number","value":65}
        ]});
        assert_eq!(
            parse_inner_screen(&screen),
            Some([512.5, 300.0, 300.0, 65.0])
        );
        let short = json!({"type":"array","value":[{"type":"number","value":1}]});
        assert_eq!(parse_inner_screen(&short), None);
        assert!(
            REACHABLE_FRAMES.contains("shadowRoot") && INNER_SCREEN.contains("mozInnerScreenX")
        );
    }
}
