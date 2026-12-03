//! Local Firefox regressions for scoped, snapshot-paginated reads.
use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use std::collections::HashSet;

async fn attempt(browser: &Browser, args: Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::path::PathBuf::from("."),
    };
    match browser.run(args, &ctx).await {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(_) => panic!("browser deferred"),
    }
}

async fn call(browser: &Browser, args: Value) -> String {
    let done = attempt(browser, args.clone()).await;
    assert!(!done.is_error, "{args}: {}", done.text);
    done.text
}

fn cursor(text: &str) -> Option<String> {
    let (_, rest) = text
        .split_once("next_cursor: ")
        .unwrap_or_else(|| panic!("missing next_cursor: {text}"));
    let value = serde_json::Deserializer::from_str(rest)
        .into_iter::<Value>()
        .next()
        .expect("cursor value")
        .expect("valid JSON cursor");
    match value {
        Value::String(cursor) if !cursor.is_empty() => {
            assert!(text.contains("truncated: true; next_cursor:"), "{text}");
            Some(cursor)
        }
        Value::Null => {
            assert!(
                text.contains("truncated: false; next_cursor: null"),
                "{text}"
            );
            None
        }
        other => panic!("invalid cursor metadata {other}: {text}"),
    }
}

fn assert_item_page(text: &str, start: usize, total: usize, cap: usize, ref_prefix: &str) {
    let end = (start + cap).min(total);
    let lines: Vec<_> = text.lines().filter(|line| line.contains("[ref_")).collect();
    assert_eq!(lines.len(), end - start, "wrong page size: {text}");
    for (line, index) in lines.into_iter().zip(start..end) {
        assert!(
            line.starts_with(&format!("button \"Item {index}\" [")),
            "wrong item order at {index}: {line}"
        );
        assert!(
            line.contains(&format!("[{ref_prefix}_{index}]")),
            "wrong ref order at {index}: {line}"
        );
    }
    if end < total {
        let token = cursor(text).expect("nonterminal cursor");
        assert_eq!(
            token.rsplit_once(':').expect("cursor offset").1,
            end.to_string()
        );
        assert!(
            text.contains(&format!("{} more not listed", total - end)),
            "{text}"
        );
    } else {
        assert!(
            cursor(text).is_none(),
            "terminal cursor must be explicit null: {text}"
        );
    }
}

async fn inspect(browser: &Browser, expression: &str) -> Value {
    let result = call(
        browser,
        json!({"action":"eval","script":format!("JSON.stringify({expression})")}),
    )
    .await;
    let raw = result
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("result: "))
        .expect("eval result");
    serde_json::from_str(raw).unwrap_or_else(|error| panic!("{error}: {result}"))
}

async fn inspect_sandbox(browser: &Browser, expression: &str) -> Value {
    browser
        .eval_sandbox_for_test(0, expression)
        .await
        .unwrap_or_else(|error| panic!("{error}: {expression}"))
}

fn reference(text: &str, marker: &str) -> String {
    let line = text
        .lines()
        .find(|line| line.contains(marker))
        .unwrap_or_else(|| panic!("{marker}: {text}"));
    let (_, rest) = line.split_once("[ref_").unwrap();
    format!("ref_{}", rest.split_once(']').unwrap().0)
}

fn refs(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once("[ref_")?;
            Some(format!("ref_{}", rest.split_once(']')?.0))
        })
        .collect()
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn viewport_cursor_continuation_preserves_scope_order_refs_and_terminal_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("viewport-pages.html");
    std::fs::write(&page, r#"<!doctype html><style>
      body { margin:0; height:1800px } button { position:absolute; left:20px; width:160px; height:30px }
      </style><button id="above" style="top:-150px">Above viewport</button>
      <button id="first" style="top:40px">Viewport first</button>
      <button id="below" style="top:1200px">Below viewport</button>
      <button id="second" style="top:90px">Viewport second</button>
      <button id="third" style="top:140px">Viewport third</button>"#).unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"))
        .with_viewport(800, 600);
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false}),
    )
    .await;
    let geometry = inspect(
        &browser,
        r#"({
      scroll:window.scrollY,
      controls:[...document.querySelectorAll('button')].map(button=>{
        const r=button.getBoundingClientRect();
        return {id:button.id,onScreen:r.bottom>0&&r.right>0&&r.top<innerHeight&&r.left<innerWidth};
      })
    })"#,
    )
    .await;
    assert_eq!(
        geometry,
        json!({"scroll":0,"controls":[
            {"id":"above","onScreen":false},{"id":"first","onScreen":true},
            {"id":"below","onScreen":false},{"id":"second","onScreen":true},
            {"id":"third","onScreen":true}
        ]})
    );
    let whole = call(&browser, json!({"action":"read_page"})).await;
    assert_eq!(refs(&whole).len(), 5, "{whole}");
    for offscreen in ["Above viewport", "Below viewport"] {
        let line = whole.lines().find(|line| line.contains(offscreen)).unwrap();
        assert!(line.contains("off-screen"), "{line}");
    }
    let labels = ["Viewport first", "Viewport second", "Viewport third"];
    let expected_refs: Vec<_> = labels
        .iter()
        .map(|label| reference(&whole, &format!("\"{label}\"")))
        .collect();
    let expected_lines: Vec<_> = labels
        .iter()
        .zip(&expected_refs)
        .map(|(label, reference)| format!("button \"{label}\" [{reference}]"))
        .collect();
    let first = call(
        &browser,
        json!({"action":"read_page","filter":"viewport","max_items":1}),
    )
    .await;
    let first_lines: Vec<_> = first
        .lines()
        .filter(|line| line.contains("[ref_"))
        .collect();
    assert_eq!(first_lines, expected_lines[..1], "{first}");
    assert_eq!(refs(&first), expected_refs[..1], "{first}");
    assert!(
        first.contains("2 more not listed; truncated: true; next_cursor:"),
        "{first}"
    );
    let token = cursor(&first).unwrap();
    assert_eq!(token.rsplit_once(':').unwrap().1, "1");
    // Deliberately send only cursor: planning defaults to page scope and 200
    // items, but continuation must retain the original viewport-only snapshot.
    let rest = call(&browser, json!({"action":"read_page","cursor":token})).await;
    let rest_lines: Vec<_> = rest.lines().filter(|line| line.contains("[ref_")).collect();
    assert_eq!(rest_lines, expected_lines[1..], "{rest}");
    assert_eq!(refs(&rest), expected_refs[1..], "{rest}");
    assert!(
        !rest.contains("Above viewport") && !rest.contains("Below viewport"),
        "{rest}"
    );
    assert!(
        rest.contains("[truncated: false; next_cursor: null]"),
        "{rest}"
    );
    assert!(cursor(&rest).is_none(), "{rest}");
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn pagination_reaches_past_two_thousand_without_recycling_refs() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("many.html");
    std::fs::write(&page, "<!doctype html><style>button {display:block}</style><main></main><script>for(let i=0;i<2105;i++){const b=document.createElement('button');b.textContent='Item '+i;document.querySelector('main').append(b)}document.addEventListener('click',e=>{if(e.target.tagName==='BUTTON')document.title=e.target.textContent})</script>").unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false}),
    )
    .await;
    let first = call(&browser, json!({"action":"read_page","max_items":200})).await;
    let first_refs = refs(&first);
    let ref_prefix = first_refs[0].rsplit_once('_').unwrap().0;
    assert_item_page(&first, 0, 2105, 200, ref_prefix);
    assert_eq!(first_refs.len(), 200);
    assert!(first.contains("1905 more not listed"), "{first}");
    // Automatic element lists must not replace the explicit read's snapshot.
    call(&browser, json!({"action":"screenshot","screenshot":false})).await;
    let mut all = first_refs.clone();
    let mut next = cursor(&first);
    while let Some(token) = next {
        let part = call(
            &browser,
            json!({"action":"read_page","cursor":token,"max_items":200}),
        )
        .await;
        assert_item_page(&part, all.len(), 2105, 200, ref_prefix);
        all.extend(refs(&part));
        next = cursor(&part);
    }
    assert_eq!(all.len(), 2105);
    assert_eq!(all.iter().collect::<HashSet<_>>().len(), 2105);
    let again = call(&browser, json!({"action":"read_page","max_items":5})).await;
    assert_eq!(refs(&again), first_refs[..5]);
    // Identity, not unchanged ordering: a reset above 2000 would silently
    // renumber this survivor and make the removed refs address replacements.
    let removed = first_refs[0].clone();
    let replaced = first_refs[2].clone();
    let survivor = first_refs[4].clone();
    call(
        &browser,
        json!({"action":"eval","script":r#"(() => {
        const main = document.querySelector('main'), buttons = [...main.children];
        buttons[0].remove();
        main.prepend(buttons[4]);
        main.append(buttons[1]);
        const replacement = document.createElement('button');
        replacement.textContent = 'Replacement zero'; main.prepend(replacement);
        const second = document.createElement('button');
        second.textContent = 'Replacement two'; buttons[2].replaceWith(second);
    })()"#}),
    )
    .await;
    let changed = call(&browser, json!({"action":"read_page","max_items":5})).await;
    assert_eq!(reference(&changed, "\"Item 4\""), survivor);
    assert_ne!(reference(&changed, "\"Replacement zero\""), removed);
    assert_ne!(reference(&changed, "\"Replacement two\""), replaced);
    call(
        &browser,
        json!({"action":"click","ref":survivor,"screenshot":false}),
    )
    .await;
    let title = call(&browser, json!({"action":"eval","script":"document.title"})).await;
    assert!(title.contains("Item 4"), "{title}");
    for reference in [removed, replaced] {
        let stale = attempt(
            &browser,
            json!({"action":"click","ref":reference,"screenshot":false}),
        )
        .await;
        assert!(
            stale.is_error
                && (stale.text.contains("no longer") || stale.text.contains("did not name")),
            "{}",
            stale.text
        );
    }
    let title = call(&browser, json!({"action":"eval","script":"document.title"})).await;
    assert!(
        title.contains("Item 4") && !title.contains("Replacement"),
        "{title}"
    );
    let again = call(&browser, json!({"action":"read_page","max_items":5})).await;
    let old = cursor(&again).unwrap();
    call(
        &browser,
        json!({"action":"eval","script":"document.querySelector('button').textContent='Changed'"}),
    )
    .await;
    let stale = attempt(&browser, json!({"action":"read_page","cursor":old})).await;
    assert!(
        stale.is_error && stale.text.contains("stale") && stale.text.contains("fresh"),
        "{}",
        stale.text
    );
    let fresh = call(&browser, json!({"action":"read_page","max_items":5})).await;
    let old = cursor(&fresh).unwrap();
    call(&browser, json!({"action":"read_page","max_items":3})).await;
    let replaced = attempt(&browser, json!({"action":"read_page","cursor":old})).await;
    assert!(
        replaced.is_error && replaced.text.contains("invalid or stale"),
        "{}",
        replaced.text
    );
    let malformed = attempt(&browser, json!({"action":"read_page","cursor":"garbage"})).await;
    assert!(
        malformed.is_error && malformed.text.contains("cursor"),
        "{}",
        malformed.text
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn focused_and_root_scopes_follow_semantics_frames_and_shadow_roots() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("scope.html");
    std::fs::write(&page, r#"<!doctype html><nav><button>Outside navigation</button></nav>
      <main><form><label>Account<input id="account"></label><button>Form submit</button></form>
      <section id="widget" tabindex="0" aria-label="Widget"><button>Local button</button><my-widget></my-widget>
      <iframe srcdoc="<button>Framed button</button>"></iframe></section><button>Outside main</button></main>
      <script>document.querySelector('my-widget').attachShadow({mode:'open'}).innerHTML='<button>Shadow button</button>'</script>"#).unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false}),
    )
    .await;
    call(
        &browser,
        json!({"action":"eval","script":"document.getElementById('account').focus()"}),
    )
    .await;
    let focused = call(&browser, json!({"action":"read_page","filter":"focused"})).await;
    assert!(
        focused.contains("Account") && focused.contains("Form submit"),
        "{focused}"
    );
    assert!(
        !focused.contains("Outside") && !focused.contains("Local button"),
        "{focused}"
    );
    let whole = call(&browser, json!({"action":"read_page"})).await;
    let root = reference(&whole, "section \"Widget\"");
    let scoped = call(&browser, json!({"action":"read_page","root_ref":root})).await;
    for name in ["Local button", "Shadow button", "Framed button"] {
        assert!(scoped.contains(name), "{name}: {scoped}");
    }
    assert!(
        !scoped.contains("Outside") && !scoped.contains("Form submit"),
        "{scoped}"
    );
    let first = call(
        &browser,
        json!({"action":"read_page","root_ref":root,"max_items":1}),
    )
    .await;
    let token = cursor(&first).unwrap();
    call(
        &browser,
        json!({"action":"eval","script":"document.getElementById('widget').remove()"}),
    )
    .await;
    for args in [
        json!({"action":"read_page","root_ref":root}),
        json!({"action":"read_page","cursor":token}),
    ] {
        let stale = attempt(&browser, args).await;
        assert!(
            stale.is_error && stale.text.contains("stale"),
            "{}",
            stale.text
        );
    }
    // Reloading the same URL still creates a different document namespace.
    call(&browser, json!({"action":"reload","screenshot":false})).await;
    let new = call(&browser, json!({"action":"read_page","max_items":1})).await;
    assert_ne!(refs(&new)[0], refs(&whole)[0]);
    let stale = attempt(&browser, json!({"action":"read_page","root_ref":root})).await;
    assert!(
        stale.is_error && stale.text.contains("different page"),
        "{}",
        stale.text
    );
    let stale = attempt(&browser, json!({"action":"read_page","cursor":token})).await;
    assert!(
        stale.is_error && stale.text.contains("cursor"),
        "{}",
        stale.text
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn cursors_and_roots_are_isolated_between_tabs_without_consuming_their_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let page_a = dir.path().join("tab-a.html");
    let page_b = dir.path().join("tab-b.html");
    std::fs::write(&page_a, format!(r#"<!doctype html><section tabindex="0" aria-label="Root A"><button>A first</button><button>A second</button></section><a href="file://{}" target="_blank">Open B</a>"#, page_b.display())).unwrap();
    std::fs::write(&page_b, r#"<!doctype html><section tabindex="0" aria-label="Root B"><button>B first</button><button>B second</button></section>"#).unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page_a.display()),"screenshot":false}),
    )
    .await;
    let a = call(&browser, json!({"action":"read_page","tab":0})).await;
    let root_a = reference(&a, "section \"Root A\"");
    let open = reference(&a, "\"Open B\"");
    call(
        &browser,
        json!({"action":"click","ref":open,"tab":0,"screenshot":false}),
    )
    .await;
    // Address B explicitly, independently of which tab native Firefox selected.
    call(&browser, json!({"action":"navigate","tab":1,"url":format!("file://{}",page_b.display()),"screenshot":false})).await;
    let b = call(&browser, json!({"action":"read_page","tab":1})).await;
    let root_b = reference(&b, "section \"Root B\"");
    let first_a = call(
        &browser,
        json!({"action":"read_page","tab":0,"root_ref":root_a,"max_items":1}),
    )
    .await;
    let first_b = call(
        &browser,
        json!({"action":"read_page","tab":1,"root_ref":root_b,"max_items":1}),
    )
    .await;
    let cursor_a = cursor(&first_a).unwrap();
    let cursor_b = cursor(&first_b).unwrap();
    for args in [
        json!({"action":"read_page","tab":1,"cursor":cursor_a}),
        json!({"action":"read_page","tab":0,"cursor":cursor_b}),
        json!({"action":"read_page","tab":1,"root_ref":root_a}),
        json!({"action":"read_page","tab":0,"root_ref":root_b}),
    ] {
        let wrong_tab = attempt(&browser, args).await;
        assert!(
            wrong_tab.is_error
                && (wrong_tab.text.contains("cursor") || wrong_tab.text.contains("different page")),
            "{}",
            wrong_tab.text
        );
    }
    // Rejections above must neither replace nor consume either issuing tab's snapshot.
    let rest_a = call(
        &browser,
        json!({"action":"read_page","tab":0,"cursor":cursor_a}),
    )
    .await;
    let rest_b = call(
        &browser,
        json!({"action":"read_page","tab":1,"cursor":cursor_b}),
    )
    .await;
    assert!(
        rest_a.contains("A first") && rest_a.contains("A second") && !rest_a.contains("B first"),
        "{rest_a}"
    );
    assert!(
        rest_b.contains("B first") && rest_b.contains("B second") && !rest_b.contains("A first"),
        "{rest_b}"
    );
    assert_eq!(
        refs(&rest_a),
        [reference(&a, "\"A first\""), reference(&a, "\"A second\"")]
    );
    assert_eq!(
        refs(&rest_b),
        [reference(&b, "\"B first\""), reference(&b, "\"B second\"")]
    );
    assert!(cursor(&rest_a).is_none() && cursor(&rest_b).is_none());
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn focused_scope_follows_deep_native_focus_and_main_or_document_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("deep-focus.html");
    std::fs::write(&page, r#"<!doctype html><label>Standalone<input id="standalone"></label>
      <main><button>Main control</button><my-outer></my-outer>
      <iframe srcdoc="<form><label>Frame field<input id='frame-field'></label><button>Frame submit</button></form><button>Frame outside form</button>"></iframe></main>
      <script>
        const outer = document.querySelector('my-outer').attachShadow({mode:'open'});
        outer.innerHTML = '<my-inner></my-inner><button>Outer shadow control</button>';
        const inner = outer.querySelector('my-inner').attachShadow({mode:'open'});
        inner.innerHTML = '<form><label>Deep shadow field<input id="shadow-field"></label><button>Deep shadow submit</button></form><button>Inner shadow outside form</button>';
      </script>"#).unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false}),
    )
    .await;
    call(&browser, json!({"action":"eval","script":"document.querySelector('my-outer').shadowRoot.querySelector('my-inner').shadowRoot.getElementById('shadow-field').focus()"})).await;
    let shadow = call(&browser, json!({"action":"read_page","filter":"focused"})).await;
    assert!(
        shadow.contains("Deep shadow field") && shadow.contains("Deep shadow submit"),
        "{shadow}"
    );
    for excluded in [
        "Standalone",
        "Main control",
        "Frame field",
        "Outer shadow control",
        "Inner shadow outside form",
    ] {
        assert!(
            !shadow.contains(excluded),
            "unexpected {excluded}: {shadow}"
        );
    }
    call(&browser, json!({"action":"eval","script":"document.querySelector('iframe').contentDocument.getElementById('frame-field').focus()"})).await;
    let frame = call(&browser, json!({"action":"read_page","filter":"focused"})).await;
    assert!(
        frame.contains("Frame field") && frame.contains("Frame submit"),
        "{frame}"
    );
    for excluded in [
        "Standalone",
        "Main control",
        "Deep shadow field",
        "Frame outside form",
    ] {
        assert!(!frame.contains(excluded), "unexpected {excluded}: {frame}");
    }
    // Focus has no semantic ancestor: prefer main, not the focused input alone.
    call(
        &browser,
        json!({"action":"eval","script":"document.getElementById('standalone').focus()"}),
    )
    .await;
    let main = call(&browser, json!({"action":"read_page","filter":"focused"})).await;
    assert!(
        main.contains("Main control")
            && main.contains("Deep shadow field")
            && main.contains("Frame field"),
        "{main}"
    );
    assert!(!main.contains("Standalone"), "{main}");
    // Without a main landmark, that same native focus falls back to the document.
    call(&browser, json!({"action":"eval","script":"(() => { const main=document.querySelector('main'); main.replaceWith(...main.childNodes); document.getElementById('standalone').focus(); })()"})).await;
    let document = call(&browser, json!({"action":"read_page","filter":"focused"})).await;
    assert!(
        document.contains("Standalone")
            && document.contains("Main control")
            && document.contains("Deep shadow field"),
        "{document}"
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn malformed_offsets_in_an_issued_snapshot_are_refused_without_consuming_it() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("offsets.html");
    std::fs::write(
        &page,
        "<!doctype html><button>First</button><button>Second</button><button>Third</button>",
    )
    .unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false}),
    )
    .await;
    let first = call(&browser, json!({"action":"read_page","max_items":1})).await;
    let issued = cursor(&first).unwrap();
    let namespace = issued.rsplit_once(':').unwrap().0;
    for offset in [
        "0",
        "-1",
        "1.5",
        "abc",
        "NaN",
        "9007199254740992",
        "3",
        "999",
        "01",
        "1e0",
        "",
    ] {
        let invalid = attempt(
            &browser,
            json!({"action":"read_page","cursor":format!("{namespace}:{offset}")}),
        )
        .await;
        assert!(
            invalid.is_error && invalid.text.contains("invalid read_page cursor offset"),
            "offset {offset}: {}",
            invalid.text
        );
    }
    let rest = call(&browser, json!({"action":"read_page","cursor":issued})).await;
    assert_eq!(refs(&rest).len(), 2, "{rest}");
    assert!(
        rest.find("Second").unwrap() < rest.find("Third").unwrap(),
        "{rest}"
    );
    assert!(cursor(&rest).is_none(), "{rest}");
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn cursor_freshness_tracks_descendant_graphs_dom_and_serialized_control_properties() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("freshness.html");
    let empty = dir.path().join("empty.html");
    let replacement = dir.path().join("replacement.html");
    std::fs::write(&empty, "<!doctype html><title>empty replacement</title>").unwrap();
    std::fs::write(
        &replacement,
        "<!doctype html><button>New frame button</button>",
    )
    .unwrap();
    std::fs::write(&page, r#"<!doctype html><button id="first">First</button>
      <input id="value" aria-label="Value" value="old"><textarea id="textarea" aria-label="Textarea">old</textarea>
      <input id="checked" aria-label="Checkbox" type="checkbox"><input id="radio" aria-label="Radio" type="radio">
      <select id="select" aria-label="Choice"><option>One</option><option>Two</option></select>
      <button id="disabled">Enabled button</button><my-widget></my-widget><late-widget></late-widget>
      <iframe id="populated" srcdoc="<section tabindex='0' aria-label='Frame root'><button>Old first</button><button>Old second</button></section><p id='frame-note'>Original frame note</p>"></iframe>
      <iframe id="empty" srcdoc="<!doctype html><title>empty original</title>"></iframe>
      <script>document.querySelector('my-widget').attachShadow({mode:'open'}).innerHTML='<button>Shadow button</button><p id="shadow-note">Original shadow note</p>'</script>"#).unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    let cases = [
        ("input value", "document.getElementById('value').value='new'".to_string()),
        ("textarea value", "document.getElementById('textarea').value='new'".into()),
        ("checked", "document.getElementById('checked').checked=true".into()),
        ("radio checked", "document.getElementById('radio').checked=true".into()),
        ("selected option", "document.getElementById('select').options[1].selected=true".into()),
        ("selected index", "document.getElementById('select').selectedIndex=1".into()),
        ("disabled", "document.getElementById('disabled').disabled=true".into()),
        // These isolated-tree changes leave listed controls and the host untouched:
        // only observation of the existing shadow/frame tree sees them.
        ("existing shadow DOM", "document.querySelector('my-widget').shadowRoot.getElementById('shadow-note').textContent='Changed shadow note'".into()),
        ("existing frame DOM", "document.getElementById('populated').contentDocument.getElementById('frame-note').textContent='Changed frame note'".into()),
        ("late shadow controls", "document.querySelector('late-widget').attachShadow({mode:'open'}).innerHTML='<button>Late button</button>'".into()),
        ("late empty shadow root", "document.querySelector('late-widget').attachShadow({mode:'open'}); null".into()),
        ("frame document navigation", format!("new Promise(resolve => {{ const frame=document.getElementById('populated'); window.previousFrameDocument=frame.contentDocument; frame.addEventListener('load',()=>resolve('loaded'),{{once:true}}); frame.contentWindow.location={}; }})", serde_json::to_string(&format!("file://{}", replacement.display())).unwrap())),
        // No old or new interactive elements exist: only document-graph identity changes.
        ("empty frame document navigation", format!("new Promise(resolve => {{ const frame=document.getElementById('empty'); frame.addEventListener('load',()=>resolve('loaded'),{{once:true}}); frame.contentWindow.location={}; }})", serde_json::to_string(&format!("file://{}", empty.display())).unwrap())),
    ];
    for (name, script) in cases {
        call(&browser, json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false})).await;
        let first = call(&browser, json!({"action":"read_page","max_items":1})).await;
        let token = cursor(&first).unwrap();
        call(&browser, json!({"action":"eval","script":script})).await;
        let stale = attempt(&browser, json!({"action":"read_page","cursor":token})).await;
        assert!(
            stale.is_error
                && stale
                    .text
                    .contains("stale read_page cursor: the page changed"),
            "{name}: {}",
            stale.text
        );
    }
    // A scoped root from a replaced descendant document must not keep walking
    // the old document merely because Firefox still calls its nodes connected.
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false}),
    )
    .await;
    let whole = call(&browser, json!({"action":"read_page"})).await;
    let root = reference(&whole, "section \"Frame root\"");
    let first = call(
        &browser,
        json!({"action":"read_page","root_ref":root,"max_items":1}),
    )
    .await;
    let token = cursor(&first).unwrap();
    let script = format!(
        "new Promise(resolve => {{ const frame=document.getElementById('populated'); frame.addEventListener('load',()=>resolve('loaded'),{{once:true}}); frame.contentWindow.location={}; }})",
        serde_json::to_string(&format!("file://{}", replacement.display())).unwrap()
    );
    call(&browser, json!({"action":"eval","script":script})).await;
    let stale = attempt(&browser, json!({"action":"read_page","cursor":token})).await;
    assert!(
        stale.is_error
            && stale
                .text
                .contains("stale read_page cursor: the page changed"),
        "scoped navigated root: {}",
        stale.text
    );
    let stale_root = attempt(&browser, json!({"action":"read_page","root_ref":root})).await;
    assert!(
        stale_root.is_error && stale_root.text.contains("stale"),
        "navigated explicit root: {}",
        stale_root.text
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn focused_scope_recognizes_all_landmarks_and_section_scoped_native_headers_and_footers() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("landmarks.html");
    std::fs::write(&page, "<!doctype html><title>landmark fixture</title>").unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false}),
    )
    .await;
    for (open, close) in [
        ("div role='search'", "div"),
        ("div role='banner'", "div"),
        ("div role='contentinfo'", "div"),
        ("div role='form' aria-label='Named form'", "div"),
        ("div role='main'", "div"),
        ("div role='navigation'", "div"),
        ("div role='complementary'", "div"),
        ("div role='region' aria-label='Named region'", "div"),
        ("search", "search"),
        ("header", "header"),
        ("footer", "footer"),
        ("form", "form"),
        ("main", "main"),
        ("nav", "nav"),
        ("aside", "aside"),
        ("section aria-label='Named section'", "section"),
    ] {
        let html = format!(
            "<main><button>Unrelated main</button></main><{open}><input id='target' aria-label='Focused field'><button>Local landmark action</button></{close}><button>Outside landmark</button>"
        );
        let script = format!(
            "(() => {{document.body.innerHTML={};document.getElementById('target').focus();}})()",
            serde_json::to_string(&html).unwrap()
        );
        call(&browser, json!({"action":"eval","script":script})).await;
        let read = call(&browser, json!({"action":"read_page","filter":"focused"})).await;
        assert!(
            read.contains("Focused field") && read.contains("Local landmark action"),
            "{open}: {read}"
        );
        assert!(
            !read.contains("Unrelated main") && !read.contains("Outside landmark"),
            "{open}: {read}"
        );
    }
    // Native header/footer within any HTML sectioning container (or its ARIA
    // equivalent) is not an independent banner/contentinfo landmark.
    for (wrapper, close) in [
        ("article", "article"),
        ("aside", "aside"),
        ("main", "main"),
        ("nav", "nav"),
        ("section", "section"),
        ("div role='article'", "div"),
        ("div role='complementary'", "div"),
        ("div role='main'", "div"),
        ("div role='navigation'", "div"),
        ("div role='region' aria-label='Inner region'", "div"),
    ] {
        for tag in ["header", "footer"] {
            let html = format!(
                "<main><button>Unrelated main</button></main><div role='region' aria-label='Outer region'><{wrapper}><{tag}><input id='target' aria-label='Focused field'></{tag}><button>Section sibling action</button></{close}></div><button>Outside region</button>"
            );
            let script = format!(
                "(() => {{document.body.innerHTML={};document.getElementById('target').focus();}})()",
                serde_json::to_string(&html).unwrap()
            );
            call(&browser, json!({"action":"eval","script":script})).await;
            let read = call(&browser, json!({"action":"read_page","filter":"focused"})).await;
            assert!(
                read.contains("Focused field") && read.contains("Section sibling action"),
                "{wrapper}/{tag}: {read}"
            );
            assert!(
                !read.contains("Unrelated main") && !read.contains("Outside region"),
                "{wrapper}/{tag}: {read}"
            );
        }
    }
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn invalidated_snapshots_release_dom_ownership_and_keep_only_stale_cursor_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("snapshot-release.html");
    std::fs::write(&page,r#"<!doctype html><section id="scope" tabindex="0" aria-label="Scoped subtree">
      <input id="value" aria-label="Current value" value="original"><my-widget></my-widget>
      <iframe srcdoc="<button>Frame control</button>"></iframe></section>
      <button>Remaining current control</button>
      <script>document.querySelector('my-widget').attachShadow({mode:'open'}).innerHTML='<button>Shadow control</button>'</script>"#).unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    const TOMBSTONE: &str = r#"({
      same:globalThis.__savedSnapshot===globalThis.__bruhReadSnapshot,
      keys:Object.keys(globalThis.__savedSnapshot).sort(),
      id:globalThis.__savedSnapshot.id,stale:globalThis.__savedSnapshot.stale
    })"#;
    for observer_callback in [true, false] {
        call(&browser,json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false})).await;
        let whole = call(&browser, json!({"action":"read_page"})).await;
        let root = reference(&whole, "section \"Scoped subtree\"");
        let first = call(
            &browser,
            json!({"action":"read_page","root_ref":root,"max_items":1}),
        )
        .await;
        let token = cursor(&first).unwrap();
        let id = token.rsplit_once(':').unwrap().0;
        let saved=inspect_sandbox(&browser,"(() => { globalThis.__savedSnapshot=globalThis.__bruhReadSnapshot; const s=globalThis.__savedSnapshot; return {elements:s.elements.length,root:!!s.root,graph:s.graph.length,observers:s.observers.length,stale:s.stale}; })()").await;
        assert!(
            saved["elements"].as_u64().unwrap() >= 4
                && saved["root"] == true
                && saved["graph"].as_u64().unwrap() >= 3
                && saved["observers"].as_u64().unwrap() >= 3,
            "{saved}"
        );
        assert_eq!(saved["stale"], false);
        if observer_callback {
            // Removing a subtree containing both a frame and shadow root must
            // release the old snapshot immediately, before any cursor is used.
            call(
                &browser,
                json!({"action":"eval","script":"document.getElementById('scope').remove()"}),
            )
            .await;
        } else {
            // A property-only edit has no MutationRecord: continuation itself
            // must invalidate, release ownership and leave the same tombstone.
            call(&browser,json!({"action":"eval","script":"document.getElementById('value').value='changed by property'"})).await;
            assert_eq!(
                inspect_sandbox(&browser, "globalThis.__savedSnapshot.stale").await,
                false
            );
            let stale = attempt(&browser, json!({"action":"read_page","cursor":token})).await;
            assert!(
                stale.is_error
                    && stale
                        .text
                        .contains("stale read_page cursor: the page changed"),
                "{}",
                stale.text
            );
        }
        let tombstone = inspect_sandbox(&browser, TOMBSTONE).await;
        assert_eq!(
            tombstone,
            json!({"same":true,"keys":["id","stale"],"id":id,"stale":true}),
            "observer callback={observer_callback}"
        );
        for _ in 0..2 {
            let stale = attempt(&browser, json!({"action":"read_page","cursor":token})).await;
            assert!(
                stale.is_error
                    && stale
                        .text
                        .contains("stale read_page cursor: the page changed"),
                "{}",
                stale.text
            );
            assert_eq!(inspect_sandbox(&browser, TOMBSTONE).await, tombstone);
        }
        let fresh = call(&browser, json!({"action":"read_page","max_items":1})).await;
        if observer_callback {
            assert!(
                fresh.contains("Remaining current control") && cursor(&fresh).is_none(),
                "{fresh}"
            );
        } else {
            let next = cursor(&fresh).unwrap();
            let rest = call(&browser, json!({"action":"read_page","cursor":next})).await;
            assert!(
                rest.contains("changed by property")
                    && rest.contains("Frame control")
                    && rest.contains("Shadow control"),
                "{rest}"
            );
            assert!(cursor(&rest).is_none());
        }
        assert_eq!(
            inspect_sandbox(&browser, "Object.keys(globalThis.__savedSnapshot).sort()").await,
            json!(["id", "stale"])
        );
    }
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn focused_slotted_controls_use_the_shadow_dialog_and_list_assignments_or_fallback_once() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("slotted-dialog.html");
    std::fs::write(&page,r#"<!doctype html><main><button>Outside</button>
      <my-dialog><button id="inside" slot="actions">Inside</button></my-dialog></main>
      <script>
        const shadow=document.querySelector('my-dialog').attachShadow({mode:'open'});
        shadow.innerHTML='<div role="dialog" aria-label="Dialog"><button id="close">Close</button><slot name="actions"><button>Fallback</button></slot></div>';
        document.getElementById('inside').focus();
      </script>"#).unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false}),
    )
    .await;
    let whole = call(&browser, json!({"action":"read_page"})).await;
    assert_eq!(refs(&whole).len(), 3, "{whole}");
    for name in ["Outside", "Inside", "Close"] {
        assert_eq!(
            whole
                .lines()
                .filter(|line| line.contains(&format!("\"{name}\"")))
                .count(),
            1,
            "{whole}"
        );
    }
    assert!(!whole.contains("Fallback"), "{whole}");
    let focused = call(&browser, json!({"action":"read_page","filter":"focused"})).await;
    assert_eq!(refs(&focused).len(), 2, "{focused}");
    assert!(
        !focused.contains("Outside") && !focused.contains("Fallback"),
        "{focused}"
    );
    for name in ["Inside", "Close"] {
        assert_eq!(
            focused
                .lines()
                .filter(|line| line.contains(&format!("\"{name}\"")))
                .count(),
            1,
            "{focused}"
        );
        assert_eq!(
            reference(&whole, &format!("\"{name}\"")),
            reference(&focused, &format!("\"{name}\""))
        );
    }
    let first = call(
        &browser,
        json!({"action":"read_page","filter":"focused","max_items":1}),
    )
    .await;
    assert!(
        first.contains("Close") && !first.contains("Inside"),
        "{first}"
    );
    let rest = call(
        &browser,
        json!({"action":"read_page","cursor":cursor(&first).unwrap()}),
    )
    .await;
    assert_eq!(refs(&rest).len(), 1, "{rest}");
    assert!(
        rest.contains("Inside") && !rest.contains("Close") && cursor(&rest).is_none(),
        "{rest}"
    );
    let first = call(
        &browser,
        json!({"action":"read_page","filter":"focused","max_items":1}),
    )
    .await;
    let token = cursor(&first).unwrap();
    call(&browser,json!({"action":"eval","script":"(() => {document.getElementById('inside').removeAttribute('slot');document.querySelector('my-dialog').shadowRoot.getElementById('close').focus();})()"})).await;
    let stale = attempt(&browser, json!({"action":"read_page","cursor":token})).await;
    assert!(
        stale.is_error && stale.text.contains("stale read_page cursor"),
        "{}",
        stale.text
    );
    let fallback = call(&browser, json!({"action":"read_page","filter":"focused"})).await;
    assert_eq!(refs(&fallback).len(), 2, "{fallback}");
    assert!(
        fallback.contains("Close")
            && fallback.contains("Fallback")
            && !fallback.contains("Inside")
            && !fallback.contains("Outside"),
        "{fallback}"
    );
    let whole = call(&browser, json!({"action":"read_page"})).await;
    assert_eq!(refs(&whole).len(), 3, "{whole}");
    assert_eq!(
        whole
            .lines()
            .filter(|line| line.contains("\"Fallback\""))
            .count(),
        1,
        "{whole}"
    );
    call(&browser,json!({"action":"eval","script":"(() => {const inside=document.getElementById('inside');inside.slot='actions';inside.focus();})()"})).await;
    let assigned = call(&browser, json!({"action":"read_page","filter":"focused"})).await;
    assert_eq!(refs(&assigned).len(), 2, "{assigned}");
    assert!(
        assigned.contains("Inside")
            && assigned.contains("Close")
            && !assigned.contains("Outside")
            && !assigned.contains("Fallback"),
        "{assigned}"
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn slotted_snapshot_freshness_observes_assigned_light_subtrees_and_discovers_their_shadow_graphs()
 {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("nested-slots.html");
    std::fs::write(&page, "<!doctype html><title>nested slot fixture</title>").unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false}),
    )
    .await;
    const INSTALL: &str = r#"(() => {
      document.body.innerHTML='<main><button>Outside</button><outer-widget></outer-widget></main>';
      const outer=document.querySelector('outer-widget').attachShadow({mode:'open'});
      outer.innerHTML='<my-dialog><button id="inside" slot="actions">Inside</button><input id="field" slot="actions" aria-label="Slotted field" value="original"><assigned-widget id="existing" slot="actions"></assigned-widget><assigned-widget id="late" slot="actions"></assigned-widget></my-dialog>';
      const host=outer.querySelector('my-dialog');
      host.attachShadow({mode:'open'}).innerHTML='<div role="dialog"><button>Close</button><slot name="actions"></slot></div>';
      const existing=outer.getElementById('existing');
      existing.attachShadow({mode:'open'}).innerHTML='<button>Nested assigned control</button><p>Unlisted note</p>';
      window.slotFixture={inside:outer.getElementById('inside'),field:outer.getElementById('field'),existing,late:outer.getElementById('late')};
      slotFixture.inside.focus();
    })()"#;
    for (name, script, observed) in [
        (
            "assigned light DOM",
            "slotFixture.inside.textContent='Changed assigned text'",
            true,
        ),
        (
            "assigned existing shadow DOM",
            "slotFixture.existing.shadowRoot.querySelector('p').textContent='Changed unlisted note'",
            true,
        ),
        (
            "assigned value property",
            "slotFixture.field.value='changed assigned property'",
            false,
        ),
        (
            "assigned empty shadow attachment",
            "slotFixture.late.attachShadow({mode:'open'});null",
            false,
        ),
        (
            "assigned populated shadow attachment",
            "slotFixture.late.attachShadow({mode:'open'}).innerHTML='<button>Late assigned control</button>'",
            false,
        ),
        (
            "slot reassignment",
            "slotFixture.inside.slot='unassigned'",
            true,
        ),
    ] {
        call(&browser, json!({"action":"eval","script":INSTALL})).await;
        assert_eq!(
            inspect(
                &browser,
                "slotFixture.inside.assignedSlot.parentElement.getAttribute('role')"
            )
            .await,
            "dialog"
        );
        let whole = call(&browser, json!({"action":"read_page"})).await;
        assert_eq!(refs(&whole).len(), 5, "{whole}");
        for label in [
            "Inside",
            "Close",
            "Slotted field",
            "Nested assigned control",
        ] {
            assert_eq!(
                whole
                    .lines()
                    .filter(|line| line.contains(&format!("\"{label}\"")))
                    .count(),
                1,
                "{whole}"
            );
        }
        let first = call(
            &browser,
            json!({"action":"read_page","filter":"focused","max_items":1}),
        )
        .await;
        assert!(
            first.contains("Close") && !first.contains("Outside"),
            "{first}"
        );
        let token = cursor(&first).unwrap();
        call(&browser, json!({"action":"eval","script":script})).await;
        assert_eq!(
            inspect_sandbox(&browser, "globalThis.__bruhReadSnapshot.stale").await,
            observed,
            "{name}"
        );
        let stale = attempt(&browser, json!({"action":"read_page","cursor":token})).await;
        assert!(
            stale.is_error
                && stale
                    .text
                    .contains("stale read_page cursor: the page changed"),
            "{name}: {}",
            stale.text
        );
        assert_eq!(
            inspect_sandbox(
                &browser,
                "Object.keys(globalThis.__bruhReadSnapshot).sort()"
            )
            .await,
            json!(["id", "stale"]),
            "{name}"
        );
    }
    call(&browser, json!({"action":"close"})).await;
}
