//! Focused smoke test against the embedded UI and real Firefox. This checks
//! opaque-origin DOM/cookie isolation and CSP-blocked API fetches, not general
//! network isolation or arbitrary browser capabilities.
use super::*;
use anyhow::{Context, ensure};
use bruh_browser::Browser;
use tokio_util::sync::CancellationToken;

const WIDGET_ID: &str = "12345678-1234-4234-8234-123456789abc";

async fn browser_action(browser: &Browser, args: Value) -> Result<bruh_core::tool::Done> {
    let action = args["action"].as_str().unwrap_or("unknown").to_owned();
    let ToolOut::Done(done) = browser.run(args, &ToolCtx { cwd: ".".into() }).await else {
        anyhow::bail!("browser action was unexpectedly deferred")
    };
    ensure!(!done.is_error, "Browser {action}: {}", done.text);
    Ok(done)
}

async fn evaluate(browser: &Browser, expression: &str) -> Result<Value> {
    let done = browser_action(browser, json!({"action":"eval","script":expression})).await?;
    Ok(done.code_value(false).map_err(anyhow::Error::msg)?["value"].clone())
}

async fn wait_for(browser: &Browser, condition: &str) -> Result<()> {
    evaluate(browser, &format!(r#"(async () => {{
      const deadline = Date.now() + 15000;
      while (!({condition})) {{
        if (Date.now() > deadline) throw new Error('Widget smoke timed out: ' + document.body.innerText);
        await new Promise(resolve => setTimeout(resolve, 100));
      }}
      return true;
    }})()"#)).await?;
    Ok(())
}

// The production bridge ignores this test-only message type. Observations are
// accepted only from the actual iframe windows and retain their opaque origin.
const OBSERVE: &str = r#"(() => {
  window.widgetSmoke = [];
  addEventListener('message', event => {
    if (event.data?.type !== 'widget-smoke:state') return;
    if (![...document.querySelectorAll('.widget-block iframe')].some(frame => frame.contentWindow === event.source)) return;
    window.widgetSmoke.push({...event.data, origin: event.origin});
  });
  for (const frame of document.querySelectorAll('.widget-block iframe'))
    frame.contentWindow.postMessage({type:'widget-smoke:report'}, '*');
  return true;
})()"#;

const TWO_REPORTS: &str = r#"['first', 'second'].every(label => window.widgetSmoke?.some(state => state.label === label))"#;

async fn submit(browser: &Browser, prompt: &str) -> Result<()> {
    evaluate(
        browser,
        "document.querySelector('textarea[aria-label=\"Message bruh\"]').focus(); true",
    )
    .await?;
    browser_action(browser, json!({"action":"type","text":prompt})).await?;
    wait_for(
        browser,
        "document.querySelector('button[aria-label=\"Send message\"]')?.disabled === false",
    )
    .await?;
    evaluate(
        browser,
        "document.querySelector('button[aria-label=\"Send message\"]').click(); true",
    )
    .await?;
    Ok(())
}

async fn assert_reports(browser: &Browser, first_count: u64) -> Result<()> {
    wait_for(browser, TWO_REPORTS).await?;
    let reports = evaluate(browser, r#"['first', 'second'].map(label => window.widgetSmoke.filter(state => state.label === label).at(-1))"#).await?;
    for (index, count) in [first_count, 40].into_iter().enumerate() {
        let report = &reports[index];
        ensure!(
            report["count"] == count,
            "Wrong widget input/state: {reports}"
        );
        ensure!(
            report["origin"] == "null",
            "Frame did not have an opaque origin: {report}"
        );
        for field in [
            "parentBlocked",
            "cookieBlocked",
            "apiBlocked",
            "inputMatches",
        ] {
            ensure!(
                report[field] == true,
                "Widget check {field} failed: {report}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs real Firefox and a loopback socket; uses an isolated browser profile"]
async fn embedded_widgets_execute_with_isolated_inputs_and_replay_after_reload() {
    let answer = format!(
        "Two instances of one saved build.\n\n```widget\n{{\"id\":\"{WIDGET_ID}\",\"data\":{{\"label\":\"first\",\"count\":1}}}}\n```\n\n```widget\n{{\"id\":\"{WIDGET_ID}\",\"data\":{{\"label\":\"second\",\"count\":40}}}}\n```"
    );
    // Optional manual verification of the documented React/Vite build, without
    // adding npm or a network dependency to this ignored smoke test.
    let artifact = std::env::var_os("BRUH_WIDGET_LIVE_HTML")
        .map(std::fs::read_to_string)
        .transpose()
        .unwrap();
    let artifact_id = "12345678-1234-4234-8234-123456789abd";
    let mut steps = json!([{"text":answer}]);
    if artifact.is_some() {
        steps.as_array_mut().unwrap().push(json!({"text":format!(
            "```widget\n{{\"id\":\"{artifact_id}\",\"data\":{{\"items\":[\"Alpha\",\"Beta\",\"Gamma\"]}}}}\n```"
        )}));
    }
    let (dir, mut server, _) = fixture(steps);
    let html = r#"<!doctype html><html><body>
<button id="increment" style="width:140px;height:44px">Increase</button>
<output id="value"></output>
<script>
(async () => {
  const input = await window.bruhWidget.ready;
  let count = input.count;
  const show = () => { document.getElementById('value').textContent = input.label + ': ' + count; };
  let parentBlocked = false, cookieBlocked = false, apiBlocked = false;
  try { void parent.document.body; } catch { parentBlocked = true; }
  try { void document.cookie; } catch { cookieBlocked = true; }
  // no-cors would resolve even without CORS read access; rejection checks the
  // frame's connect-src policy rather than confusing CORS with network denial.
  try { await fetch('/api/widgets/12345678-1234-4234-8234-123456789abc', {mode:'no-cors', credentials:'include'}); }
  catch { apiBlocked = true; }
  const report = () => parent.postMessage({type:'widget-smoke:state', label:input.label, count,
    parentBlocked, cookieBlocked, apiBlocked, inputMatches:window.bruhWidget.data.label === input.label}, '*');
  document.getElementById('increment').addEventListener('click', () => { count++; show(); report(); });
  addEventListener('message', event => {
    if (event.source === parent && event.data?.type === 'widget-smoke:report') report();
  });
  show();
  report();
})();
</script></body></html>"#;
    let definition =
        serde_json::to_vec(&json!({"id":WIDGET_ID,"title":"Firefox smoke","html":html})).unwrap();
    let widgets = dir.path().join("web-widgets");
    std::fs::create_dir_all(&widgets).unwrap();
    let definition_path = widgets.join(format!("{WIDGET_ID}.json"));
    std::fs::write(&definition_path, &definition).unwrap();
    if let Some(html) = &artifact {
        std::fs::write(
            widgets.join(format!("{artifact_id}.json")),
            serde_json::to_vec(&json!({"id":artifact_id,"title":"Docs React smoke","html":html}))
                .unwrap(),
        )
        .unwrap();
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    Arc::get_mut(&mut server)
        .unwrap()
        .options
        .allowed_hosts
        .push(address.to_string());
    let shutdown = CancellationToken::new();
    let mut serving = tokio::spawn({
        let server = server.clone();
        let shutdown = shutdown.clone();
        async move { server.serve(listener, shutdown.cancelled_owned()).await }
    });
    let browser = Browser::at("firefox".into())
        .with_profile(dir.path().join("profile"))
        .with_headless(true)
        .with_shots_in(dir.path().join("shots"));

    let result = tokio::time::timeout(Duration::from_secs(120), async {
        browser_action(&browser, json!({"action":"navigate","url":format!("http://{address}/")})).await?;
        wait_for(&browser, "document.querySelector('#access-key') !== null").await?;
        evaluate(&browser, "document.querySelector('#access-key').focus(); true").await?;
        browser_action(&browser, json!({"action":"type","text":TOKEN})).await?;
        browser_action(&browser, json!({"action":"key","keys":"Enter"})).await?;
        wait_for(&browser, "document.querySelector('textarea[aria-label=\"Message bruh\"]') !== null && document.querySelector('#access-key') === null").await?;
        evaluate(&browser, OBSERVE).await?;
        submit(&browser, "Show both widget inputs").await?;
        assert_reports(&browser, 1).await?;
        let frames = evaluate(&browser, "[...document.querySelectorAll('.widget-block iframe')].map(frame => ({src:frame.getAttribute('src'), sandbox:frame.getAttribute('sandbox'), ready:frame.getAttribute('aria-busy')}))").await?;
        ensure!(frames.as_array().is_some_and(|frames| frames.len() == 2), "Expected two widget frames: {frames}");
        for frame in frames.as_array().unwrap() {
            ensure!(frame["src"] == format!("/api/widgets/{WIDGET_ID}/frame") && frame["sandbox"] == "allow-scripts" && frame["ready"] == "false", "Wrong frame boundary/readiness: {frame}");
        }

        // Browser input, not parent DOM access, clicks inside the opaque frame.
        let point = evaluate(&browser, r#"(async () => {
          const frame = document.querySelector('.widget-block iframe');
          frame.scrollIntoView({block:'center', behavior:'instant'});
          await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
          const rect = frame.getBoundingClientRect();
          return {x:Math.round(rect.left + 60), y:Math.round(rect.top + 30)};
        })()"#).await?;
        browser_action(&browser, json!({"action":"click","x":point["x"],"y":point["y"]})).await?;
        wait_for(&browser, "window.widgetSmoke.some(state => state.label === 'first' && state.count === 2)").await?;
        assert_reports(&browser, 2).await?;

        browser_action(&browser, json!({"action":"reload"})).await?;
        wait_for(&browser, "document.querySelectorAll('.widget-block iframe[aria-busy=\"false\"]').length === 2").await?;
        evaluate(&browser, OBSERVE).await?;
        assert_reports(&browser, 1).await?;
        ensure!(std::fs::read(&definition_path)? == definition, "Reusing/reloading changed the saved definition");
        if artifact.is_some() {
            submit(&browser, "Show the documented React item filter").await?;
            wait_for(&browser, "document.querySelectorAll('.widget-block iframe[aria-busy=\"false\"]').length === 3").await?;
            let text = browser_action(&browser, json!({"action":"text"})).await?;
            ensure!(["Alpha", "Beta", "Gamma"].iter().all(|item| text.text.contains(item)), "React module did not render its input: {}", text.text);
            let point = evaluate(&browser, r#"(async () => {
              const frame = [...document.querySelectorAll('.widget-block iframe')].at(-1);
              frame.scrollIntoView({block:'center', behavior:'instant'});
              await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
              const rect = frame.getBoundingClientRect();
              return {x:Math.round(rect.left + 60), y:Math.round(rect.top + 20)};
            })()"#).await?;
            browser_action(&browser, json!({"action":"click","x":point["x"],"y":point["y"]})).await?;
            browser_action(&browser, json!({"action":"type","text":"bet"})).await?;
            let text = browser_action(&browser, json!({"action":"text"})).await?;
            ensure!(text.text.contains("Beta") && !text.text.contains("Alpha") && !text.text.contains("Gamma"), "React filter did not update: {}", text.text);
        }
        Ok::<(), anyhow::Error>(())
    }).await.context("Firefox widget smoke exceeded 120 seconds").and_then(|result| result);

    // Close both owners even when an assertion above fails.
    let browser_closed = browser_action(&browser, json!({"action":"close"})).await;
    shutdown.cancel();
    let served = tokio::time::timeout(Duration::from_secs(15), &mut serving).await;
    if served.is_err() {
        serving.abort();
        let _ = serving.await;
    }
    result.unwrap();
    browser_closed.unwrap();
    served.expect("web server did not stop").unwrap().unwrap();
}

/// The normal native browser tool, not a custom BiDi client, can inspect a
/// credential-free local preview even when the configured base cannot be read.
#[tokio::test]
#[ignore = "needs real Firefox; isolated empty profile and private local files"]
async fn native_browser_inspects_local_widget_preview_without_web_credentials() {
    let (dir, server, _) = fixture(json!([]));
    let source = dir.path().join("inspect.html");
    std::fs::write(&source, r#"<!doctype html><button style="width:120px;height:44px" id="increase">Increase</button><span id="value"></span><script>
      (async()=>{ const data=await window.bruhWidget.ready; let count=data.count;
      const show=()=>document.getElementById('value').textContent='Preview count '+count;
      document.getElementById('increase').onclick=()=>{count++;show()};show() })();
    </script>"#).unwrap();
    let definition = server
        .widgets
        .publish(&source, "Native browser preview".into())
        .unwrap();
    let ctx = ToolCtx {
        cwd: dir.path().into(),
    };
    let ToolOut::Done(rendered) = server
        .widgets
        .run(
            json!({"action":"render","id":definition.id,"data":{"count":7}}),
            &ctx,
        )
        .await
    else {
        panic!()
    };
    assert!(!rendered.is_error, "{}", rendered.text);
    let rendered: Value = serde_json::from_str(&rendered.text).unwrap();
    let ToolOut::Done(preview) = server
        .widgets
        .run(
            json!({"action":"preview","instance":rendered["instance"]}),
            &ctx,
        )
        .await
    else {
        panic!()
    };
    assert!(!preview.is_error, "{}", preview.text);
    let preview: Value = serde_json::from_str(&preview.text).unwrap();
    let broken = dir.path().join("broken-base");
    std::fs::create_dir(&broken).unwrap();
    std::fs::write(broken.join("cookies.sqlite"), "not a cookie database").unwrap();
    let browser = Browser::at("firefox".into())
        .with_profile(broken)
        .with_headless(true)
        .with_shots_in(dir.path().join("shots"));
    let result = async {
        browser_action(&browser, json!({"action":"navigate","url":preview["local_preview_url"],"fresh_profile":true})).await?;
        wait_for(&browser, "document.querySelector('iframe')?.getAttribute('aria-busy') === 'false'").await?;
        let text = browser_action(&browser, json!({"action":"text"})).await?;
        ensure!(text.text.contains("Preview count 7"), "Native text did not see widget frame: {}", text.text);
        let point = evaluate(&browser, "(()=>{const r=document.querySelector('iframe').getBoundingClientRect();return {x:Math.round(r.left+60),y:Math.round(r.top+30)}})()").await?;
        browser_action(&browser, json!({"action":"click","x":point["x"],"y":point["y"]})).await?;
        let text = browser_action(&browser, json!({"action":"text"})).await?;
        ensure!(text.text.contains("Preview count 8"), "Native pointer did not reach widget: {}", text.text);
        let shot = browser_action(&browser, json!({"action":"screenshot"})).await?;
        ensure!(!shot.images.is_empty(), "Native screenshot did not return pixels");
        Ok::<(), anyhow::Error>(())
    }.await;
    let closed = browser_action(&browser, json!({"action":"close"})).await;
    server.close().await;
    result.unwrap();
    closed.unwrap();
}
