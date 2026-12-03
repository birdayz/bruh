//! Local Firefox regressions for document-bound action refs and frame-ref cleanup.
use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};

async fn attempt(browser: &Browser, args: Value) -> Done {
    match browser.run(args, &ToolCtx { cwd: ".".into() }).await {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(_) => panic!("browser deferred"),
    }
}

async fn call(browser: &Browser, args: Value) -> String {
    let done = attempt(browser, args.clone()).await;
    assert!(!done.is_error, "{args}: {}", done.text);
    done.text
}

async fn probe(browser: &Browser, tab: usize, expression: &str) -> Value {
    let text = call(
        browser,
        json!({"action":"eval","tab":tab,"script":format!("JSON.stringify({expression})")}),
    )
    .await;
    let raw = text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("result: "))
        .expect("eval result");
    serde_json::from_str(raw).unwrap_or_else(|error| panic!("{error}: {text}"))
}

fn reference(text: &str, marker: &str) -> String {
    let line = text
        .lines()
        .find(|line| line.contains(marker))
        .unwrap_or_else(|| panic!("no {marker}: {text}"));
    let (_, rest) = line.split_once("[ref_").expect("ref line");
    format!("ref_{}", rest.split_once(']').unwrap().0)
}

fn slot(reference: &str) -> usize {
    reference.rsplit_once('_').unwrap().1.parse().unwrap()
}

const STATE: &str = r#"({
    text: document.getElementById('text').value,
    textarea: document.getElementById('textarea').value,
    editor: document.getElementById('editor').textContent,
    checked: document.getElementById('checkbox').checked,
    radio: document.getElementById('radio').checked,
    choice: document.getElementById('choice').value,
    files: [...document.getElementById('file').files].map(file => file.name),
    scroll: [window.scrollX, window.scrollY],
    changes: window.changes
})"#;

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn foreign_document_refs_cannot_edit_upload_or_scroll_matching_slots_in_another_tab() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.html");
    let b = dir.path().join("b.html");
    let initial_file = dir.path().join("initial.txt");
    let replacement_file = dir.path().join("replacement.txt");
    std::fs::write(&initial_file, "synthetic initial upload").unwrap();
    std::fs::write(&replacement_file, "synthetic replacement upload").unwrap();
    for (path, label) in [(&a, "A"), (&b, "B")] {
        std::fs::write(path, format!(r#"<!doctype html>
          <input id="text" aria-label="Text control" value="{label} text">
          <textarea id="textarea" aria-label="Textarea control">{label} textarea</textarea>
          <div id="editor" contenteditable="true" aria-label="Editor control">{label} editor</div>
          <input id="checkbox" type="checkbox" aria-label="Checkbox control">
          <input id="radio" type="radio" aria-label="Radio control">
          <select id="choice" aria-label="Choice control"><option value="one">One</option><option value="two">Two</option></select>
          <input id="file" type="file" aria-label="File control">
          <a href="file://{}" target="_blank">Open other tab</a>
          <div style="height:3000px"></div><button id="bottom">Bottom control</button>
          <script>window.changes=0;document.addEventListener('input',()=>window.changes++);document.addEventListener('change',()=>window.changes++)</script>"#, b.display())).unwrap();
    }
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(&browser, json!({"action":"navigate","tab":0,"url":format!("file://{}",a.display()),"screenshot":false})).await;
    let read_a = call(&browser, json!({"action":"read_page","tab":0})).await;
    let open = reference(&read_a, "\"Open other tab\"");
    call(
        &browser,
        json!({"action":"click","tab":0,"ref":open,"screenshot":false}),
    )
    .await;
    call(&browser, json!({"action":"navigate","tab":1,"url":format!("file://{}",b.display()),"screenshot":false})).await;
    let read_b = call(&browser, json!({"action":"read_page","tab":1})).await;
    for label in [
        "Text control",
        "Textarea control",
        "Editor control",
        "Checkbox control",
        "Radio control",
        "Choice control",
        "File control",
        "Bottom control",
    ] {
        let foreign = reference(&read_a, &format!("\"{label}\""));
        let target = reference(&read_b, &format!("\"{label}\""));
        assert_eq!(
            slot(&foreign),
            slot(&target),
            "numeric slots must collide for {label}"
        );
        assert_ne!(
            foreign.rsplit_once('_').unwrap().0,
            target.rsplit_once('_').unwrap().0,
            "documents need distinct namespaces"
        );
    }
    // An existing synthetic upload makes accidental replacement detectable.
    let target_file = reference(&read_b, "\"File control\"");
    call(&browser, json!({"action":"form_input","tab":1,"ref":target_file,"value":initial_file.to_str().unwrap(),"screenshot":false})).await;
    let before_a = probe(&browser, 0, STATE).await;
    let before_b = probe(&browser, 1, STATE).await;
    assert_eq!(before_b["files"], json!(["initial.txt"]));
    assert_eq!(before_b["scroll"], json!([0, 0]));
    let text = reference(&read_a, "\"Text control\"");
    let textarea = reference(&read_a, "\"Textarea control\"");
    let editor = reference(&read_a, "\"Editor control\"");
    let checkbox = reference(&read_a, "\"Checkbox control\"");
    let radio = reference(&read_a, "\"Radio control\"");
    let choice = reference(&read_a, "\"Choice control\"");
    let file = reference(&read_a, "\"File control\"");
    let bottom = reference(&read_a, "\"Bottom control\"");
    let path = replacement_file.to_str().unwrap();
    let cases = [
        json!({"action":"type","tab":1,"ref":text,"text":"foreign edit","screenshot":false}),
        json!({"action":"type","tab":1,"ref":editor,"text":"foreign editor edit","screenshot":false}),
        json!({"action":"form_input","tab":1,"ref":text,"value":"foreign text","screenshot":false}),
        json!({"action":"form_input","tab":1,"ref":textarea,"value":"foreign textarea","screenshot":false}),
        json!({"action":"form_input","tab":1,"ref":editor,"value":"foreign editor","screenshot":false}),
        json!({"action":"form_input","tab":1,"ref":checkbox,"value":true,"screenshot":false}),
        json!({"action":"form_input","tab":1,"ref":radio,"value":true,"screenshot":false}),
        json!({"action":"form_input","tab":1,"ref":choice,"value":"two","screenshot":false}),
        json!({"action":"form_input","tab":1,"ref":file,"value":path,"screenshot":false}),
        json!({"action":"form_fill","tab":1,"fields":[{"ref":text,"value":"foreign text"}],"screenshot":false}),
        json!({"action":"form_fill","tab":1,"fields":[{"ref":checkbox,"value":true}],"screenshot":false}),
        json!({"action":"form_fill","tab":1,"fields":[{"ref":radio,"value":true}],"screenshot":false}),
        json!({"action":"form_fill","tab":1,"fields":[{"ref":choice,"value":"two"}],"screenshot":false}),
        json!({"action":"form_fill","tab":1,"fields":[{"ref":file,"value":path}],"screenshot":false}),
        json!({"action":"scroll_to","tab":1,"ref":bottom,"screenshot":false}),
    ];
    for args in cases {
        let rejected = attempt(&browser, args.clone()).await;
        assert!(
            rejected.is_error
                && rejected
                    .text
                    .contains("the ref belongs to a different page or tab"),
            "{args}: {}",
            rejected.text
        );
        assert_eq!(
            probe(&browser, 1, STATE).await,
            before_b,
            "foreign action mutated target: {args}"
        );
        assert_eq!(
            probe(&browser, 0, STATE).await,
            before_a,
            "foreign action mutated issuing document: {args}"
        );
    }
    // The target's own refs must still work through each distinct caller path.
    call(&browser, json!({"action":"type","tab":1,"ref":reference(&read_b,"\"Text control\""),"text":" allowed","screenshot":false})).await;
    call(&browser, json!({"action":"form_input","tab":1,"ref":reference(&read_b,"\"Textarea control\""),"value":"allowed textarea","screenshot":false})).await;
    call(
        &browser,
        json!({"action":"form_fill","tab":1,"fields":[
        {"ref":reference(&read_b,"\"Checkbox control\""),"value":true},
        {"ref":reference(&read_b,"\"Radio control\""),"value":true},
        {"ref":reference(&read_b,"\"Choice control\""),"value":"two"},
        {"ref":target_file,"value":path}
    ],"screenshot":false}),
    )
    .await;
    call(&browser, json!({"action":"scroll_to","tab":1,"ref":reference(&read_b,"\"Bottom control\""),"screenshot":false})).await;
    let after = probe(&browser, 1, STATE).await;
    assert_eq!(after["text"], "B text allowed");
    assert_eq!(after["textarea"], "allowed textarea");
    assert_eq!(after["checked"], true);
    assert_eq!(after["radio"], true);
    assert_eq!(after["choice"], "two");
    assert_eq!(after["files"], json!(["replacement.txt"]));
    assert!(after["scroll"][1].as_u64().unwrap() > 0, "{after}");
    assert_eq!(probe(&browser, 0, STATE).await, before_a);
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn four_iframe_navigations_release_old_document_refs_without_reusing_their_slots() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("parent.html");
    for generation in 0..=4 {
        std::fs::write(dir.path().join(format!("frame-{generation}.html")), format!(r#"<!doctype html><input aria-label="Frame field" value="generation {generation}"><button onclick="parent.document.title='clicked generation {generation}'">Frame button {generation}</button>"#)).unwrap();
    }
    std::fs::write(&page, r#"<!doctype html><button>Top survivor</button><iframe src="frame-0.html" style="width:600px;height:200px"></iframe>"#).unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",page.display()),"screenshot":false}),
    )
    .await;
    let initial = call(&browser, json!({"action":"read_page"})).await;
    let top = reference(&initial, "\"Top survivor\"");
    let mut obsolete = vec![
        reference(&initial, "\"Frame field\""),
        reference(&initial, "\"Frame button 0\""),
    ];
    let mut previous_len = browser
        .eval_sandbox_for_test(0, "globalThis.__bruhRefs.length")
        .await
        .unwrap()
        .as_u64()
        .unwrap();
    for generation in 1..=4 {
        let url = serde_json::to_string(&format!(
            "file://{}",
            dir.path()
                .join(format!("frame-{generation}.html"))
                .display()
        ))
        .unwrap();
        let script = format!(
            "new Promise(resolve => {{const frame=document.querySelector('iframe');frame.addEventListener('load',()=>resolve('loaded'),{{once:true}});frame.contentWindow.location={url};}})"
        );
        call(&browser, json!({"action":"eval","script":script})).await;
        let current = call(&browser, json!({"action":"read_page"})).await;
        assert_eq!(reference(&current, "\"Top survivor\""), top);
        let field = reference(&current, "\"Frame field\"");
        let button = reference(&current, &format!("\"Frame button {generation}\""));
        assert!(slot(&field) >= previous_len as usize && slot(&button) >= previous_len as usize);
        let table = browser
            .eval_sandbox_for_test(0, "globalThis.__bruhRefs.map((el,index)=>el?{index,current:el.ownerDocument===document||el.ownerDocument===document.querySelector('iframe').contentDocument}:null)")
            .await
            .unwrap();
        let table = table.as_array().unwrap();
        assert_eq!(
            table.len(),
            previous_len as usize + 2,
            "generation {generation}: {table:?}"
        );
        assert_eq!(
            table.iter().filter(|entry| !entry.is_null()).count(),
            3,
            "generation {generation}: {table:?}"
        );
        for reference in &obsolete {
            assert!(
                table[slot(reference)].is_null(),
                "obsolete ref {reference} still retains its old document after generation {generation}"
            );
        }
        for reference in [&top, &field, &button] {
            assert_eq!(
                table[slot(reference)]["current"],
                true,
                "{reference}: {table:?}"
            );
        }
        call(&browser, json!({"action":"form_input","ref":field,"value":format!("edited {generation}"),"screenshot":false})).await;
        assert_eq!(
            probe(
                &browser,
                0,
                "document.querySelector('iframe').contentDocument.querySelector('input').value"
            )
            .await,
            format!("edited {generation}")
        );
        call(
            &browser,
            json!({"action":"click","ref":button,"screenshot":false}),
        )
        .await;
        assert_eq!(
            probe(&browser, 0, "document.title").await,
            format!("clicked generation {generation}")
        );
        let stale = attempt(
            &browser,
            json!({"action":"click","ref":obsolete.last().unwrap(),"screenshot":false}),
        )
        .await;
        assert!(
            stale.is_error && stale.text.contains("did not name"),
            "{}",
            stale.text
        );
        previous_len = table.len() as u64;
        obsolete.extend([field, button]);
    }
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn replaced_frame_refs_fail_every_action_path_before_a_fresh_read() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent.html");
    let replacement = dir.path().join("new.html");
    let upload = dir.path().join("synthetic.txt");
    std::fs::write(&upload, "synthetic upload").unwrap();
    for (name, generation) in [("old.html", "old"), ("new.html", "new")] {
        std::fs::write(dir.path().join(name), format!(r#"<!doctype html>
          <input id="type" aria-label="Type field" value="{generation} type">
          <input id="input" aria-label="Input field" value="{generation} input">
          <input id="fill" aria-label="Fill field" value="{generation} fill">
          <input id="checked" type="checkbox" aria-label="Checked field">
          <select id="select" aria-label="Selected field"><option value="one">One</option><option value="two">Two</option></select>
          <input id="file-input" type="file" aria-label="Input upload">
          <input id="file-fill" type="file" aria-label="Fill upload">
          <button id="click" onclick="window.clicked++">Click target</button>
          <div style="height:3000px"></div><button>Scroll target</button>
          <script>window.clicked=0;window.changes=0;document.addEventListener('input',()=>window.changes++);document.addEventListener('change',()=>window.changes++)</script>"#)).unwrap();
    }
    std::fs::write(
        &parent,
        "<!doctype html><iframe src='old.html' style='width:900px;height:400px'></iframe>",
    )
    .unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("file://{}",parent.display()),"screenshot":false}),
    )
    .await;
    let old = call(&browser, json!({"action":"read_page"})).await;
    let url = serde_json::to_string(&format!("file://{}", replacement.display())).unwrap();
    call(&browser,json!({"action":"eval","script":format!("new Promise(resolve=>{{const frame=document.querySelector('iframe');frame.addEventListener('load',()=>resolve('loaded'),{{once:true}});frame.contentWindow.location={url};}})")})).await;
    const FRAME_STATE: &str = r#"(() => {
      const frame=document.querySelector('iframe'), doc=frame.contentDocument, win=frame.contentWindow;
      return {values:['type','input','fill'].map(id=>doc.getElementById(id).value),
        checked:doc.getElementById('checked').checked, selected:doc.getElementById('select').value,
        files:['file-input','file-fill'].map(id=>[...doc.getElementById(id).files].map(file=>file.name)),
        scroll:[window.scrollY,win.scrollY],clicked:win.clicked,changes:win.changes};
    })()"#;
    let before = probe(&browser, 0, FRAME_STATE).await;
    assert_eq!(
        before["values"],
        json!(["new type", "new input", "new fill"])
    );
    // No read_page or action-list producer runs between the navigation and
    // these attempts. Each path gets a distinct still-retained old ref.
    let cases = [
        json!({"action":"type","ref":reference(&old,"\"Type field\""),"text":"bad","screenshot":false}),
        json!({"action":"form_input","ref":reference(&old,"\"Input field\""),"value":"bad","screenshot":false}),
        json!({"action":"form_fill","fields":[{"ref":reference(&old,"\"Fill field\""),"value":"bad"}],"screenshot":false}),
        json!({"action":"form_input","ref":reference(&old,"\"Checked field\""),"value":true,"screenshot":false}),
        json!({"action":"form_fill","fields":[{"ref":reference(&old,"\"Selected field\""),"value":"two"}],"screenshot":false}),
        json!({"action":"form_input","ref":reference(&old,"\"Input upload\""),"value":upload.to_str().unwrap(),"screenshot":false}),
        json!({"action":"form_fill","fields":[{"ref":reference(&old,"\"Fill upload\""),"value":upload.to_str().unwrap()}],"screenshot":false}),
        json!({"action":"click","ref":reference(&old,"\"Click target\""),"screenshot":false}),
        json!({"action":"scroll_to","ref":reference(&old,"\"Scroll target\""),"screenshot":false}),
    ];
    for args in cases {
        let rejected = attempt(&browser, args.clone()).await;
        assert!(
            rejected.is_error
                && rejected
                    .text
                    .contains("the element is no longer in the active page"),
            "{args}: {}",
            rejected.text
        );
        assert_eq!(probe(&browser, 0, FRAME_STATE).await, before, "{args}");
    }
    let table = browser
        .eval_sandbox_for_test(0, "globalThis.__bruhRefs")
        .await
        .unwrap();
    // Every failed action also releases its obsolete node, retaining only null slots.
    assert!(
        table.as_array().unwrap().iter().all(Value::is_null),
        "{table}"
    );
    let current = call(&browser, json!({"action":"read_page"})).await;
    let current_ref = reference(&current, "\"Input field\"");
    assert!(slot(&current_ref) >= 9, "old slots must not be recycled");
    call(&browser,json!({"action":"form_input","ref":current_ref,"value":"allowed current edit","screenshot":false})).await;
    assert_eq!(
        probe(
            &browser,
            0,
            "document.querySelector('iframe').contentDocument.getElementById('input').value"
        )
        .await,
        "allowed current edit"
    );
    call(&browser, json!({"action":"close"})).await;
}
