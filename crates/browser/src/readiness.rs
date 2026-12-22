//! Bounded DOM readiness across replacement documents, not network idle.
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;

use crate::{
    DOM_QUIET_MS, LOAD_POLL, ScriptException, arm_dom_script, bidi, eval, eval_main_world,
};

/// A literal visible-text condition, a visible CSS match in the top document,
/// or a JavaScript expression that is truthy in the page.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WaitFor {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    selector: Option<String>,
    /// Evaluated in the page's own realm, where its globals are: data a page
    /// keeps in a variable (`window.g_listviews`) changes no DOM to wait for.
    #[serde(default)]
    js: Option<String>,
}

impl WaitFor {
    pub(crate) fn validate(&self) -> Result<()> {
        match (&self.text, &self.selector, &self.js) {
            (Some(text), None, None) | (None, Some(text), None) | (None, None, Some(text))
                if !text.trim().is_empty() =>
            {
                Ok(())
            }
            _ => bail!("`wait_for` needs exactly one nonempty `text`, `selector` or `js`"),
        }
    }

    pub(crate) fn has_handle(&self, broker: &bruh_secrets::SecretBroker) -> bool {
        self.text
            .as_deref()
            .is_some_and(|s| broker.contains_active_handle_str(s))
            || self
                .selector
                .as_deref()
                .is_some_and(|s| broker.contains_active_handle_str(s))
            || self
                .js
                .as_deref()
                .is_some_and(|s| broker.contains_active_handle_str(s))
    }

    /// The page-realm check for a `js` condition: truthy, awaited, and an
    /// exception (a global not defined yet) is simply not yet.
    fn js_probe(&self) -> Option<String> {
        self.js.as_deref().map(|js| {
            format!("(async () => {{ try {{ return !!(await ({js}\n)); }} catch (_) {{ return false; }} }})()")
        })
    }
}

#[derive(Debug, Deserialize)]
struct Observation {
    url: String,
    ready_state: String,
    content: bool,
    busy: bool,
    redirect: bool,
    matched: bool,
    quiet_ms: f64,
    age_ms: f64,
    /// How long the explicit condition has matched without a sample that did
    /// not, on the page clock.
    #[serde(default)]
    matched_ms: f64,
    #[serde(default)]
    error: Option<String>,
}

/// A quiet empty shell gets more patience than a document with usable content.
const CONTENT_GRACE_MS: f64 = 1_000.0;
const EMPTY_GRACE_MS: f64 = 1_500.0;

/// How long an explicit condition must hold, unbroken, before a page that never
/// goes quiet is accepted anyway. A streaming page — search results appended
/// for half a minute — has what the caller asked for long before it stops
/// changing, and DOM quiet would spend the whole budget on every call.
const MATCH_HOLD_MS: f64 = 1_500.0;

fn ready(sample: &Observation) -> bool {
    settled(sample) && sample.quiet_ms >= DOM_QUIET_MS as f64
}

/// Everything readiness asks for except DOM quiet.
fn settled(sample: &Observation) -> bool {
    sample.ready_state != "loading"
        && !sample.busy
        && !sample.redirect
        && sample.matched
        && sample.age_ms
            >= if sample.content {
                CONTENT_GRACE_MS
            } else {
                EMPTY_GRACE_MS
            }
}

/// An explicit condition that has held long enough to be trusted while the
/// DOM keeps changing. Only for `wait_for`: automatic readiness has no named
/// condition to trust instead of quiet.
fn held(sample: &Observation) -> bool {
    settled(sample) && sample.matched_ms >= MATCH_HOLD_MS
}

fn script(
    condition: Option<&WaitFor>,
    js_matched: Option<bool>,
    reset: bool,
    epoch: u64,
) -> String {
    let condition = condition
        .map(|c| json!({ "text": c.text, "selector": c.selector, "js_matched": js_matched }));
    format!(
        r##"(() => {{
  const __bruhReadiness = true;
  // A cached document retains its globals. A new wait must not inherit its
  // aged watcher; pageshow also distinguishes reactivation within one wait.
  if (!globalThis.__bruhReadinessActivation) {{
    const activation = globalThis.__bruhReadinessActivation = {{generation: 0}};
    window.addEventListener('pageshow', () => {{ activation.generation++; }});
  }}
  const activation = globalThis.__bruhReadinessActivation.generation;
  const epoch = '{epoch}';
  if ({reset} || !globalThis.__bruhDomWatch || typeof globalThis.__bruhDomWatch.sample !== 'function'
      || globalThis.__bruhDomWatch.readinessEpoch !== epoch
      || globalThis.__bruhDomWatch.readinessActivation !== activation) {{
    {arm};
  }}
  const watch = globalThis.__bruhDomWatch;
  watch.readinessEpoch = epoch;
  watch.readinessActivation = activation;
  const now = performance.now();
  const condition = {condition};
  const composedParent = node => node.assignedSlot || node.parentElement || node.getRootNode().host;
  const renderedInDetails = node => {{
    for (let branch = node, parent = composedParent(node); parent; branch = parent, parent = composedParent(parent)) {{
      if (parent.tagName === 'DETAILS' && !parent.open) {{
        const summary = Array.from(parent.children).find(child => child.tagName === 'SUMMARY');
        if (branch !== summary) return false;
      }}
    }}
    return true;
  }};
  const effectiveVisibility = el => {{
    if (!renderedInDetails(el)) return false;
    const style = getComputedStyle(el);
    if (style.visibility === 'hidden' || style.visibility === 'collapse') return false;
    for (let node = el; node; node = composedParent(node)) {{
      const inherited = getComputedStyle(node);
      if (inherited.display === 'none' || inherited.contentVisibility === 'hidden' || Number(inherited.opacity) === 0) return false;
    }}
    return true;
  }};
  const visible = el => {{
    const box = el.getBoundingClientRect();
    return box.width > 0 && box.height > 0 && effectiveVisibility(el);
  }};
  const roots = [];
  const visit = root => {{
    roots.push(root);
    for (const el of root.querySelectorAll('*')) if (el.shadowRoot) visit(el.shadowRoot);
  }};
  visit(document);
  // Follow the composed tree in reading order, including assigned slots.
  // Range geometry establishes whether text renders; CSS white-space and
  // block/BR boundaries determine the literal text a reader sees.
  const textOf = start => {{
  // A document can be between roots: a framework replacing it, or a
  // redirect tearing it down. Nothing rendered is empty text, not an error.
  if (!start) return '';
  let text = '', preserved = false, structuralBreaks = 0, nativeTail = false;
  const lineBreak = (count = 1, explicit = false) => {{
    if (!preserved && !nativeTail) text = text.replace(/[ \t]+$/, '');
    if (explicit) {{ text += '\n'; structuralBreaks = 0; }}
    else if (text) {{
      text += '\n'.repeat(Math.max(0, count - structuralBreaks));
      structuralBreaks = Math.max(count, structuralBreaks);
    }}
    preserved = false;
    nativeTail = false;
  }};
  // Native innerText owns CSS whitespace, word context and locale-specific
  // transforms whenever a rendered light-DOM subtree can be read intact.
  // Recurse only at composed-tree cuts and opacity exclusions, which innerText
  // cannot represent; never insert wrappers or change the page's selection.
  const nativeEligibility = new WeakMap();
  const nativeEligible = el => {{
    if (nativeEligibility.has(el)) return nativeEligibility.get(el);
    // Descendant SVG nodes need not implement innerText to remain inside an
    // HTML ancestor's native read; only actual composed/visibility cuts matter.
    let eligible = !el.shadowRoot
      && !(el.tagName === 'SLOT' && el.assignedNodes({{flatten:true}}).length);
    if (eligible) for (const child of el.children) {{
      const style = getComputedStyle(child);
      if (style.display === 'none' || style.contentVisibility === 'hidden') continue;
      if (Number(style.opacity) === 0 || !nativeEligible(child)) {{ eligible = false; break; }}
    }}
    nativeEligibility.set(el, eligible);
    return eligible;
  }};
  const languageOf = node => {{
    for (let el = node.parentElement || (node.parentNode && node.parentNode.host); el; el = el.parentElement || el.getRootNode().host) {{
      const declared = el.getAttribute('lang') ?? el.getAttributeNS('http://www.w3.org/XML/1998/namespace', 'lang');
      if (declared !== null) {{
        try {{ return Intl.getCanonicalLocales(declared)[0]; }} catch (_) {{ return undefined; }}
      }}
    }}
    return undefined;
  }};
  const renderText = node => {{
    if (node.nodeType === Node.TEXT_NODE) {{
      const owner = node.assignedSlot || node.parentElement || (node.parentNode && node.parentNode.host);
      if (!owner || !renderedInDetails(node) || !effectiveVisibility(owner)) return;
      const range = node.ownerDocument.createRange();
      range.selectNodeContents(node);
      if (!Array.from(range.getClientRects()).some(r => r.width > 0 && r.height > 0)) return;
      const style = getComputedStyle(owner);
      let part = node.textContent.replace(/\r\n?/g, '\n');
      if (style.whiteSpace === 'normal' || style.whiteSpace === 'nowrap') {{
        part = part.replace(/[ \t\n\f]+/g, ' ');
        if (!text || text.endsWith('\n') || (!preserved && text.endsWith(' '))) part = part.replace(/^ +/, '');
      }} else if (style.whiteSpace === 'pre-line') {{
        part = part.replace(/[ \t\f]+/g, ' ').replace(/ *\n */g, '\n');
        if (!text || text.endsWith('\n') || (!preserved && text.endsWith(' '))) part = part.replace(/^ +/, '');
      }}
      const language = languageOf(node);
      if (style.textTransform === 'uppercase') part = part.toLocaleUpperCase(language);
      else if (style.textTransform === 'lowercase') part = part.toLocaleLowerCase(language);
      else if (style.textTransform === 'capitalize') {{
        // Inline markup does not start a new word. Keep the preceding
        // composed text as context without transforming that preceding run.
        const prefix = text.length;
        part = (text + part).replace(/(^|[^\p{{L}}\p{{N}}\p{{M}}'’])(\p{{L}})/gu,
          (match, gap, letter, index) => index + gap.length >= prefix ? gap + letter.toLocaleUpperCase(language) : match).slice(prefix);
      }}
      text += part;
      nativeTail = false;
      structuralBreaks = 0;
      preserved = !['normal', 'nowrap', 'pre-line'].includes(style.whiteSpace);
      return;
    }}
    if (node.nodeType !== Node.ELEMENT_NODE && node.nodeType !== Node.DOCUMENT_FRAGMENT_NODE) return;
    let block = false, boundary = 1, cell = false, row = false, ownVisible = false;
    if (node.nodeType === Node.ELEMENT_NODE) {{
      const style = getComputedStyle(node);
      if (!renderedInDetails(node) || style.display === 'none' || style.contentVisibility === 'hidden' || Number(style.opacity) === 0) return;
      if (node.tagName === 'BR') {{ if (effectiveVisibility(node)) lineBreak(1, true); return; }}
      ownVisible = effectiveVisibility(node);
      cell = style.display === 'table-cell';
      row = style.display === 'table-row';
      block = ownVisible && !cell && !row && style.display !== 'table-row-group'
        && style.display !== 'table-header-group' && style.display !== 'table-footer-group'
        && style.display !== 'contents' && !style.display.startsWith('inline')
        && style.display !== 'ruby' && style.display !== 'ruby-text';
      boundary = node.tagName === 'P' ? 2 : 1;
      if (block) lineBreak(boundary);
    }}
    if (node.nodeType === Node.ELEMENT_NODE && 'innerText' in node && nativeEligible(node)) {{
      const nativeText = node.innerText;
      if (nativeText) {{
        text += nativeText;
        nativeTail = true;
        structuralBreaks = 0;
        preserved = !['normal', 'nowrap', 'pre-line'].includes(getComputedStyle(node).whiteSpace);
      }}
    }} else {{
    let children = node.shadowRoot ? node.shadowRoot.childNodes : node.childNodes;
    if (node.tagName === 'SLOT') {{
      const assigned = node.assignedNodes({{flatten:true}});
      if (assigned.length) children = assigned;
    }}
    for (const child of children) renderText(child);
    }}
    if (ownVisible && node.nextElementSibling) {{
      if (cell) text += '\t';
      if (row) lineBreak(1, true);
    }}
    if (block) lineBreak(boundary);
  }};
  renderText(start);
  // Required structural breaks at the outer edge are not rendered text;
  // literal/native newlines are never included in this marker count.
  if (structuralBreaks) text = text.slice(0, -structuralBreaks);
  return text;
  }};
  const text = textOf(document.body || document.documentElement);
  const signature = watch.sample({{visible, textOf}});
  if (watch.readinessSample !== undefined && signature !== watch.readinessSample) {{
    watch.changed = true;
    watch.last = now;
  }}
  watch.readinessSample = signature;
  let matched = !condition, error = null;
  // A no-break space looks like a space, and `text` reports it as one.
  const spaces = value => value.replace(/[\u00a0\u202f]/g, ' ');
  if (condition && condition.js_matched != null) matched = condition.js_matched;
  if (condition && condition.text != null) matched = spaces(text).includes(spaces(condition.text));
  if (condition && condition.selector != null) {{
    try {{ matched = roots.some(root => Array.from(root.querySelectorAll(condition.selector)).some(visible)); }}
    catch (e) {{ error = 'invalid wait_for selector: ' + e.message; }}
  }}
  const visibleControls = roots.flatMap(root => Array.from(root.querySelectorAll({controls}))).filter(visible);
  // Meaningful content is composed text or a rendered control, not the
  // container's own rectangle: display:contents landmarks have no such box.
  const hasContent = (root, renderedText) => renderedText.trim().length > 0 || visibleControls.some(control => {{
    if (root === document) return true;
    for (let node = control; node; node = composedParent(node)) if (node === root) return true;
    return false;
  }});
  const content = hasContent(document, text);
  const busy = roots.some(root => Array.from(root.querySelectorAll('body[aria-busy="true"],main[aria-busy="true"],[role="main"][aria-busy="true"]'))
    .some(el => visible(el) || (effectiveVisibility(el) && hasContent(el, textOf(el)))));
  const redirect = !(condition && matched) && (!!document.querySelector('meta[http-equiv="refresh" i]')
      || (text.trim().length < 500 && /^redirect(?:ing)?(?:\s|[.…:!]|$)/i.test(text.trim())));
  // The visibility-filtered sampler covers current rendered text and controls.
  // Changes to condition/busy/redirect semantics restart that same quiet window
  // even when no visible control attribute or text changed.
  const readinessSignature = JSON.stringify([text, matched, content, busy, redirect]);
  if (watch.readinessSignature !== undefined && watch.readinessSignature !== readinessSignature) {{
    watch.changed = true;
    watch.last = now;
  }}
  watch.readinessSignature = readinessSignature;
  // One sample that does not match restarts the hold; a new watch (a new
  // wait, document or reactivation) starts without one.
  if (!matched) watch.readinessMatchedSince = undefined;
  else if (watch.readinessMatchedSince === undefined) watch.readinessMatchedSince = now;
  return JSON.stringify({{
    url: location.href, ready_state: document.readyState, content, busy, redirect,
    matched, quiet_ms: now - watch.last, age_ms: now - (watch.started ?? watch.last),
    matched_ms: matched ? now - watch.readinessMatchedSince : 0, error,
  }});
}})()"##,
        arm = arm_dom_script(),
        condition = condition.unwrap_or(serde_json::Value::Null),
        controls =
            serde_json::to_string(&format!("{},iframe,canvas,img", crate::refs::INTERACTIVE))
                .expect("the control selector is JSON"),
    )
}

/// What a readiness observation concluded. The model reads its line
/// (`Display`); code reads its fields (`code`).
#[derive(Debug, Clone)]
pub(crate) struct Readiness {
    /// `ready`, `empty`, `loading` or `redirecting`.
    state: &'static str,
    timed_out: bool,
    elapsed_ms: u128,
    /// Whether the last observation matched the caller's condition, when
    /// there was one.
    matched: Option<bool>,
    /// The condition was accepted after holding this long on a page whose DOM
    /// never went quiet.
    changing_ms: Option<u64>,
    /// The deadline passed with a condition named: what the caller should know.
    condition_note: bool,
}

impl std::fmt::Display for Readiness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "readiness: {}; timed_out: {}; elapsed_ms: {}",
            self.state, self.timed_out, self.elapsed_ms
        )?;
        if self.condition_note {
            let observed = match self.matched {
                Some(true) => "matched",
                Some(false) => "unmatched",
                None => "unobserved",
            };
            write!(
                f,
                "; readiness deadline reached; last_observed_condition: {observed}; inspect the condition and document state"
            )?;
        }
        if let Some(ms) = self.changing_ms {
            write!(
                f,
                "; dom: still changing (wait_for matched for {ms} ms; more content may still arrive)"
            )?;
        }
        Ok(())
    }
}

impl Readiness {
    /// The same conclusion as fields, for code.
    pub(crate) fn code(&self) -> serde_json::Value {
        let mut code = json!({
            "state": self.state,
            "timed_out": self.timed_out,
            "elapsed_ms": self.elapsed_ms,
        });
        if let Some(matched) = self.matched {
            code["matched"] = json!(matched);
        }
        if self.changing_ms.is_some() {
            code["changing"] = json!(true);
        }
        code
    }
}

/// Each evaluate is itself bounded by the remaining budget. A script refusal
/// during a redirect is transient; an invalid selector is a caller error. An
/// exception thrown by the observation script itself is retried until the
/// deadline — a document being replaced can fail any sample once — and only
/// reported when no sample succeeded after it.
pub(crate) async fn wait(
    client: &bidi::Client,
    context: &str,
    condition: Option<&WaitFor>,
    within: Duration,
) -> Result<Readiness> {
    static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);
    let epoch = NEXT_EPOCH.fetch_add(1, Ordering::Relaxed);
    let started = tokio::time::Instant::now();
    let deadline = started + within;
    let mut first = true;
    let mut previous_url = None;
    let mut last = None;
    let mut transitioning = false;
    let mut script_error: Option<anyhow::Error> = None;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let js_matched = match condition.and_then(WaitFor::js_probe) {
            Some(probe) => {
                match tokio::time::timeout(remaining, eval_main_world(client, context, &probe))
                    .await
                {
                    Ok(Ok(raw)) => Some(raw == "true"),
                    Ok(Err(error)) if transient_realm_error(&error) => {
                        transitioning = true;
                        Some(false)
                    }
                    // The probe catches what the expression throws, so what
                    // escapes it is the expression failing to parse.
                    Ok(Err(error)) if error.downcast_ref::<ScriptException>().is_some() => {
                        bail!("invalid wait_for js: {error}");
                    }
                    Ok(Err(error)) => {
                        return Err(error).context("readiness observation failed");
                    }
                    Err(_) => break,
                }
            }
            None => None,
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let expression = script(condition, js_matched, first, epoch);
        first = false;
        match tokio::time::timeout(remaining, eval(client, context, &expression)).await {
            Ok(Ok(raw)) => {
                script_error = None;
                let sample = serde_json::from_str::<Observation>(&raw)
                    .context("the browser returned an invalid readiness observation")?;
                {
                    if let Some(error) = &sample.error {
                        bail!("{error}");
                    }
                    transitioning = previous_url.as_ref().is_some_and(|url| url != &sample.url)
                        || sample.redirect;
                    previous_url = Some(sample.url.clone());
                    // Router guards can leave an old page (or an empty shell)
                    // unchanged while sequential data requests resolve. This is
                    // not general network idle: only this context's fetch/XHR
                    // count, and an explicit visible condition remains decisive.
                    let data_busy = condition.is_none()
                        && client.data_requests_busy(context, Duration::from_millis(DOM_QUIET_MS));
                    let quiet = ready(&sample) && !data_busy;
                    if quiet || (condition.is_some() && held(&sample)) {
                        let state = if sample.content { "ready" } else { "empty" };
                        let mut readiness =
                            outcome(state, false, started, condition, Some(sample.matched));
                        if !quiet {
                            readiness.changing_ms = Some(sample.matched_ms.round() as u64);
                        }
                        return Ok(readiness);
                    }
                    last = Some(sample);
                }
            }
            Ok(Err(error)) if transient_realm_error(&error) => transitioning = true,
            Ok(Err(error)) if error.downcast_ref::<ScriptException>().is_some() => {
                transitioning = true;
                script_error = Some(error);
            }
            Ok(Err(error)) => return Err(error).context("readiness observation failed"),
            Err(_) => break,
        }
        tokio::time::sleep(
            LOAD_POLL.min(deadline.saturating_duration_since(tokio::time::Instant::now())),
        )
        .await;
    }
    if let Some(error) = script_error {
        return Err(error).context("readiness observation failed");
    }
    let state = if transitioning || last.as_ref().is_some_and(|sample| sample.redirect) {
        "redirecting"
    } else {
        "loading"
    };
    Ok(outcome(
        state,
        true,
        started,
        condition,
        last.as_ref().map(|sample| sample.matched),
    ))
}

/// Realm replacement is the one retryable protocol failure here. A missing tab,
/// dead transport, invalid selector, or ordinary script error must retain its
/// diagnostic instead of becoming a successful redirect timeout.
fn transient_realm_error(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}").to_ascii_lowercase();
    [
        "no such realm",
        "realm was destroyed",
        "execution context was destroyed",
        "document was unloaded",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

fn outcome(
    state: &'static str,
    timed_out: bool,
    started: tokio::time::Instant,
    condition: Option<&WaitFor>,
    last_matched: Option<bool>,
) -> Readiness {
    Readiness {
        state,
        timed_out,
        elapsed_ms: started.elapsed().as_millis(),
        matched: condition.and(last_matched),
        changing_ms: None,
        condition_note: condition.is_some() && timed_out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Observation {
        Observation {
            url: "fixture".into(),
            ready_state: "interactive".into(),
            content: true,
            busy: false,
            redirect: false,
            matched: true,
            quiet_ms: 500.0,
            age_ms: 1000.0,
            matched_ms: 0.0,
            error: None,
        }
    }

    #[test]
    fn a_condition_that_holds_is_ready_while_the_dom_keeps_changing() {
        let mut s = sample();
        s.quiet_ms = 0.0;
        s.age_ms = 30_000.0;
        s.matched_ms = 1_499.0;
        assert!(!ready(&s) && !held(&s));
        s.matched_ms = 1_500.0;
        assert!(held(&s) && !ready(&s));
        // Holding replaces only DOM quiet; every other veto stands.
        s.busy = true;
        assert!(!held(&s));
        s.busy = false;
        s.redirect = true;
        assert!(!held(&s));
        s.redirect = false;
        s.ready_state = "loading".into();
        assert!(!held(&s));
        s.ready_state = "interactive".into();
        s.matched = false;
        assert!(!held(&s));
        s.matched = true;
        s.content = false;
        s.age_ms = 1_499.0;
        assert!(!held(&s), "an empty page still gets its longer grace");
    }

    #[test]
    fn readiness_requires_quiet_and_hydration_grace_not_network_complete() {
        let mut s = sample();
        assert!(ready(&s));
        s.age_ms = 999.0;
        assert!(!ready(&s));
        s.age_ms = 1000.0;
        s.quiet_ms = 499.0;
        assert!(!ready(&s));
        s.quiet_ms = 500.0;
        s.busy = true;
        assert!(!ready(&s));
    }

    #[test]
    fn empty_redirects_and_explicit_conditions_are_not_ready_early() {
        let mut s = sample();
        s.content = false;
        assert!(!ready(&s));
        s.age_ms = 1500.0;
        assert!(ready(&s));
        s.redirect = true;
        assert!(!ready(&s));
        s.redirect = false;
        s.matched = false;
        assert!(!ready(&s));
        s.matched = true;
        s.ready_state = "loading".into();
        assert!(!ready(&s));
    }

    #[test]
    fn a_js_condition_is_one_of_three_and_its_probe_forgives_what_it_throws() {
        let parse = |v: serde_json::Value| serde_json::from_value::<WaitFor>(v).unwrap();
        let js = parse(json!({ "js": "window.g_listviews" }));
        assert!(js.validate().is_ok());
        let probe = js.js_probe().unwrap();
        assert!(
            probe.contains("await (window.g_listviews\n)")
                && probe.contains("catch (_) { return false; }"),
            "{probe}"
        );
        assert!(parse(json!({ "text": "a" })).js_probe().is_none());
        for bad in [
            json!({ "js": " " }),
            json!({ "js": "x", "selector": "y" }),
            json!({}),
        ] {
            assert!(parse(bad.clone()).validate().is_err(), "{bad}");
        }
        // The observation script compares the page realm's answer, and a
        // document between roots reads as empty text rather than throwing.
        let observed = script(Some(&js), Some(true), false, 0);
        assert!(observed.contains("\"js_matched\":true"), "{observed}");
        assert!(observed.contains("if (!start) return '';"));
    }

    #[tokio::test]
    #[ignore = "needs a real Firefox; controlled page clock, no network"]
    async fn effective_visibility_changes_restart_the_quiet_window() {
        use bruh_core::tool::{Tool, ToolCtx, ToolOut};
        async fn evaluate(browser: &crate::Browser, expression: &str) -> String {
            let ToolOut::Done(out) = browser
                .run(
                    json!({"action":"eval", "script":expression}),
                    &ToolCtx { cwd: ".".into() },
                )
                .await
            else {
                panic!("deferred")
            };
            assert!(!out.is_error, "{}", out.text);
            out.text
                .lines()
                .next()
                .unwrap()
                .strip_prefix("result: ")
                .unwrap()
                .to_string()
        }
        let dir = tempfile::tempdir().unwrap();
        let browser = crate::Browser::named("firefox".into())
            .unwrap()
            .with_profile(dir.path().join("profile"))
            .with_shots_in(dir.path().join("shots"));
        evaluate(&browser, "document.body.innerHTML='<div id=veil style=opacity:0><button id=ready>Ready</button></div>'; window.clock=0; performance.now=()=>window.clock; 'set'").await;
        let condition = WaitFor {
            text: None,
            selector: Some("#ready".into()),
            js: None,
        };
        let first: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, true, 0)).await,
        )
        .unwrap();
        assert!(!first.matched && !first.content);
        evaluate(
            &browser,
            "window.clock=1200; document.getElementById('veil').style.opacity=1; 'revealed'",
        )
        .await;
        let revealed: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, false, 0)).await,
        )
        .unwrap();
        assert!(revealed.matched && revealed.content);
        assert_eq!(revealed.quiet_ms, 0.0, "the reveal must restart DOM quiet");
        assert!(!ready(&revealed));
        evaluate(&browser, "window.clock=1699").await;
        let early: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, false, 0)).await,
        )
        .unwrap();
        assert_eq!(early.quiet_ms, 499.0);
        assert!(!ready(&early));
        evaluate(&browser, "window.clock=1700").await;
        let quiet: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, false, 0)).await,
        )
        .unwrap();
        assert_eq!(quiet.quiet_ms, 500.0);
        assert!(ready(&quiet));

        evaluate(&browser, r#"document.body.innerHTML='<main id=visible>Done</main><section hidden role=main aria-busy=false><input id=hiddenInput></section><div id=host></div>'; const shadow=document.getElementById('host').attachShadow({mode:'open'}); shadow.innerHTML='<section hidden role=main aria-busy=false><input id=hiddenShadowInput></section><button id=visibleShadow>Shadow</button>'; window.clock=0; 'reset'"#).await;
        let condition = WaitFor {
            text: Some("Done".into()),
            selector: None,
            js: None,
        };
        let _: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, true, 0)).await,
        )
        .unwrap();
        let churn = r#"(() => { document.querySelector('[hidden]').setAttribute('aria-busy', String(window.clock % 3 === 0)); document.getElementById('hiddenInput').value=String(window.clock); const root=document.getElementById('host').shadowRoot; root.querySelector('[hidden]').setAttribute('aria-busy', String(window.clock % 3 !== 0)); root.getElementById('hiddenShadowInput').value=String(window.clock); return 'churn'; })()"#;
        evaluate(&browser, &format!("window.clock=1200; {churn}")).await;
        let hidden: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, false, 0)).await,
        )
        .unwrap();
        assert_eq!(hidden.quiet_ms, 1200.0);
        assert!(hidden.matched && hidden.content && !hidden.busy && ready(&hidden));

        evaluate(&browser, &format!("window.clock=1300; document.getElementById('visible').textContent='Done final'; document.getElementById('host').shadowRoot.getElementById('visibleShadow').textContent='Shadow final'; {churn}")).await;
        let text_change: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, false, 0)).await,
        )
        .unwrap();
        assert_eq!(text_change.quiet_ms, 0.0);
        assert!(
            !ready(&text_change),
            "current visible text must be resampled"
        );

        evaluate(&browser, &format!("window.clock=1800; document.getElementById('host').shadowRoot.getElementById('visibleShadow').value='updated'; {churn}")).await;
        let property_change: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, false, 0)).await,
        )
        .unwrap();
        assert_eq!(property_change.quiet_ms, 0.0);
        assert!(
            !ready(&property_change),
            "current visible control properties must be resampled"
        );

        evaluate(&browser, &format!("window.clock=2300; {churn}")).await;
        let quiet: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, false, 0)).await,
        )
        .unwrap();
        assert_eq!(quiet.quiet_ms, 500.0);
        assert!(ready(&quiet));

        evaluate(&browser, "window.clock=3500").await;
        let new_wait: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, false, 1)).await,
        )
        .unwrap();
        assert_eq!(new_wait.age_ms, 0.0, "a wait owns its observation epoch");
        assert_eq!(new_wait.quiet_ms, 0.0);
        assert!(!ready(&new_wait));

        evaluate(&browser, "window.clock=5000; dispatchEvent(new PageTransitionEvent('pageshow', {persisted:true})); 'restored'").await;
        let reactivated: Observation = serde_json::from_str(
            &evaluate(&browser, &script(Some(&condition), None, false, 1)).await,
        )
        .unwrap();
        assert_eq!(
            reactivated.age_ms, 0.0,
            "reactivation restarts grace even within the same wait"
        );
        assert_eq!(reactivated.quiet_ms, 0.0);
        assert!(!ready(&reactivated));
    }

    #[test]
    fn only_identifiable_realm_replacement_is_retryable() {
        assert!(transient_realm_error(&anyhow::anyhow!("no such realm")));
        for message in [
            "no such frame",
            "the browser session is gone",
            "ReferenceError: broken",
            "connection reset",
        ] {
            assert!(
                !transient_realm_error(&anyhow::anyhow!(message)),
                "{message}"
            );
        }
    }

    #[test]
    fn readiness_phase_is_independent_of_screenshot_settling() {
        let browser = crate::Browser::at("/not/a/browser".into());
        for (action, before) in [
            (
                json!({"action":"set_viewport", "viewport":"1920x1080"}),
                false,
            ),
            (
                json!({"action":"eval", "script":"document.body.textContent='Ready'"}),
                false,
            ),
            (json!({"action":"click", "x":1, "y":1}), false),
            (json!({"action":"read_page"}), true),
            (json!({"action":"text"}), true),
            (json!({"action":"console"}), true),
        ] {
            let args: crate::Args = serde_json::from_value(action).unwrap();
            assert_eq!(browser.plan(&args).unwrap().waits_before(), before);
        }
    }

    #[test]
    fn bad_wait_options_fail_planning_before_launch() {
        let browser = crate::Browser::at("/not/a/browser".into());
        for value in [
            json!({"action":"navigate", "url":"example.test", "wait_for":{}}),
            json!({"action":"navigate", "url":"example.test", "timeout_ms":30001}),
            json!({"action":"tabs", "wait_for":{"text":"Ready"}}),
            json!({"action":"close", "timeout_ms":1}),
        ] {
            let args: crate::Args = serde_json::from_value(value).unwrap();
            assert!(browser.plan(&args).is_err());
        }
    }

    #[test]
    fn conditions_are_exactly_one_nonempty_literal_or_selector() {
        for value in [
            json!({}),
            json!({"text":""}),
            json!({"selector":" "}),
            json!({"text":"a", "selector":"b"}),
        ] {
            assert!(
                serde_json::from_value::<WaitFor>(value)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        for value in [json!({"text":"Ready"}), json!({"selector":"#ready"})] {
            assert!(
                serde_json::from_value::<WaitFor>(value)
                    .unwrap()
                    .validate()
                    .is_ok()
            );
        }
    }
}
