//! Run the viewer's wheel observer against a fake document. Live Firefox
//! separately checks real event delivery and cross-process scrolling.
use rquickjs::{Context, Runtime};

const WHEEL: &str = include_str!("../src/live/wheel.js");

#[test]
fn a_wheel_passes_only_at_an_uncontained_edge_after_handlers_have_run() {
    let rt = Runtime::new().unwrap();
    let ctx = Context::full(&rt).unwrap();
    ctx.with(|ctx| {
        ctx.eval::<(), _>(format!("globalThis.wheel = ({WHEEL})")).unwrap();
        ctx.eval::<(), _>(r#"
            let listener;
            const window = {
              addEventListener(type, cb) { if (type === 'wheel') listener = cb; },
              removeEventListener(type, cb) { if (listener === cb) listener = null; },
              getComputedStyle(el) { return el.style; },
            };
            const document = {defaultView: window, elementFromPoint: () => list};
            const page = document.scrollingElement = {
              nodeType: 1, ownerDocument: document, getRootNode: () => document,
              style: {}, clientHeight: 800, scrollHeight: 800, scrollTop: 0,
            };
            const list = {...page, parentElement: page, clientHeight: 200, style: {overflowY: 'auto'}};
            function pass(deltaY, cancelled = false, trusted = true) {
              wheel();
              const event = {isTrusted: trusted, composedPath: () => [list], deltaY, deltaX: 0};
              listener(event);
              event.defaultPrevented = cancelled;
              const result = __bruhWheelEnd();
              if (listener || globalThis.__bruhWheelEnd) throw Error('observer still installed');
              return result;
            }
        "#).unwrap();
        for (expr, expected) in [
            ("pass(100)", false),
            ("pass(-100)", true),
            ("pass(-100, true)", false),
            ("pass(-100, false, false)", false),
            ("list.scrollTop = 600; pass(100)", true),
            ("list.style.overscrollBehaviorY = 'contain'; pass(100)", false),
            ("list.style.overscrollBehaviorY = 'auto'; page.scrollHeight = 1200; pass(100)", false),
            ("page.scrollBy = d => page.scrollTop += d.top; wheel(50, 80, 0, 100)", false),
            ("page.scrollTop === 100", true),
        ] {
            assert_eq!(ctx.eval::<bool, _>(expr).unwrap(), expected, "{expr}");
        }
    });
}
