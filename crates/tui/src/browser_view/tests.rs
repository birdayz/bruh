use super::*;
use pb::browser_input_event::Kind;
use pb::browser_pointer::Type as Pointer;

struct Refused;

impl BrowserView for Refused {
    fn pin(self: Arc<Self>) -> Arc<dyn BrowserView> {
        self
    }
    fn agents(&self) -> Vec<String> {
        vec!["root".into()]
    }
    fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        unreachable!()
    }
    fn status(&self, _: &str) -> BoxFuture<'static, Option<pb::BrowserStatus>> {
        unreachable!()
    }
    fn open(&self, _: &str) -> BoxFuture<'static, Result<()>> {
        unreachable!()
    }
    fn frame(
        &self,
        _: &str,
        _: Option<String>,
        _: u32,
    ) -> BoxFuture<'static, Result<pb::GetBrowserFrameResponse>> {
        unreachable!()
    }
    fn take_control(&self, _: &str) -> BoxFuture<'static, Result<()>> {
        unreachable!()
    }
    fn release_control(&self, agent: &str) -> BoxFuture<'static, Result<()>> {
        assert_eq!(agent, "root");
        Box::pin(async { anyhow::bail!("refused\nrelease details") })
    }
    fn set_private(&self, _: &str, _: bool) -> Result<()> {
        unreachable!()
    }
    fn mark(&self, _: &str, _: String) -> BoxFuture<'static, Result<()>> {
        unreachable!()
    }
    fn input(&self, _: &str, _: Vec<pb::BrowserInputEvent>) -> BoxFuture<'static, Result<()>> {
        unreachable!()
    }
}

#[tokio::test]
async fn handback_refusal_is_feedback_but_screen_errors_still_propagate() {
    let mut panel = Panel::new("root".into(), caps(Protocol::Blocks, false));
    panel.took = true;
    let message = "could not hand the browser back: refused\nrelease details";
    let fullscreen = finish_browser(Ok(()), &Refused, &panel)
        .await
        .unwrap()
        .transpose();
    assert_eq!(fullscreen.unwrap_err().to_string(), message);
    let mut ui = crate::tests::ui(false);
    ui.browser_returned(finish_browser(Ok(()), &Refused, &panel).await)
        .unwrap();
    assert_eq!(ui.message.as_deref(), Some(message));
    let failure = finish_browser(Err(anyhow::anyhow!("screen lost")), &Refused, &panel).await;
    assert_eq!(
        ui.browser_returned(failure).unwrap_err().to_string(),
        "screen lost"
    );
}

#[test]
fn frame_quality_ignores_isolated_delays_and_requires_stable_recovery() {
    let mut quality = FrameQuality::default();
    let slow = Duration::from_millis(250);
    let fast = Duration::from_millis(100);
    let middle = Duration::from_millis(150);
    for elapsed in [slow, fast, slow, middle, slow] {
        quality.observe(elapsed);
        assert_eq!(quality.jpeg(), 100);
    }
    quality.observe(slow);
    assert_eq!(quality.jpeg(), 92);
    assert_eq!(quality.channel_levels(), 24);
    for elapsed in [fast, fast, fast, middle, fast, fast, fast] {
        quality.observe(elapsed);
        assert_eq!(quality.jpeg(), 92);
    }
    quality.observe(fast);
    assert_eq!(quality.jpeg(), 100);
}

#[test]
fn frame_quality_steps_between_full_and_the_previous_fixed_quality() {
    let mut quality = FrameQuality::default();
    for expected in [92, 85, 85] {
        for _ in 0..2 {
            quality.observe(Duration::from_secs(1));
        }
        assert_eq!(quality.jpeg(), expected);
    }
    for expected in [92, 100, 100] {
        for _ in 0..4 {
            quality.observe(Duration::from_millis(20));
        }
        assert_eq!(quality.jpeg(), expected);
    }
}

#[test]
fn a_still_page_sharpens_once_even_when_the_refresh_is_slow() {
    let mut quality = FrameQuality::default();
    let slow = Duration::from_secs(1);
    quality.observe(slow);
    quality.observe(slow);
    quality.unchanged();
    quality.observe(slow);
    quality.unchanged();
    assert_eq!(quality.jpeg(), 92);
    quality.unchanged();
    assert_eq!(quality.jpeg(), 100);
    quality.observe(slow);
    assert_eq!(quality.jpeg(), 100);
    for _ in 0..10 {
        quality.unchanged();
        assert_eq!(quality.jpeg(), 100);
    }
}

/// A pointer event's type, point and button.
fn pointer(event: &pb::BrowserInputEvent) -> (Option<Pointer>, f64, f64, u32) {
    let Some(Kind::Pointer(p)) = &event.kind else {
        panic!("{event:?}");
    };
    (p.r#type.as_known(), p.x, p.y, p.button)
}

fn caps(protocol: Protocol, pixel_mouse: bool) -> Caps {
    Caps {
        protocol,
        sixel_foot: false,
        pixel_mouse,
        cell: Some((10, 20)),
    }
}

fn status(human: bool) -> pb::BrowserStatus {
    pb::BrowserStatus {
        agent: "root".into(),
        running: true,
        viewport_width: 1000,
        viewport_height: 500,
        tabs: vec![
            pb::BrowserTab {
                id: "a".into(),
                url: "https://a.example/".into(),
                title: "A".into(),
                ..Default::default()
            },
            pb::BrowserTab {
                id: "b".into(),
                url: "https://b.example/".into(),
                title: "B".into(),
                ..Default::default()
            },
        ],
        active_tab: "a".into(),
        control: if human {
            pb::BrowserControl::BROWSER_CONTROL_HUMAN
        } else {
            pb::BrowserControl::BROWSER_CONTROL_AGENT
        }
        .into(),
        ..Default::default()
    }
}

/// A 100x26 terminal of 10x20 cells: tabs take row 1, the footer row 25.
fn fitted(protocol: Protocol, pixel_mouse: bool) -> Panel {
    let mut panel = Panel::new("root".into(), caps(protocol, pixel_mouse));
    panel.status = Some(status(false));
    panel.fit(Rect::new(0, 0, 100, 26));
    panel
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

#[test]
fn the_picture_fills_the_rows_between_headline_and_footer() {
    let panel = fitted(Protocol::Kitty, false);
    let at = panel.target.unwrap();
    // 1000x460 px of area for a 2:1 page: 920x460, centred.
    assert_eq!((at.width, at.height), (920, 460));
    assert_eq!(at.origin, (40, 40));
}

#[test]
fn a_click_in_cells_lands_on_the_page_point_under_it() {
    let mut panel = fitted(Protocol::Kitty, false);
    // The cell at column 50, row 13: its centre is pixel (505, 270).
    let outcome = panel.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 50, 13));
    assert_eq!(outcome, Outcome::Do(Command::Take));
    let (kind, x, y, button) = pointer(&panel.pending[1]);
    assert_eq!((kind, button), (Some(Pointer::TYPE_DOWN), 0));
    assert!((x - (505.0 - 40.0) / 920.0 * 1000.0).abs() < 1e-9);
    assert!((y - (270.0 - 40.0) / 460.0 * 500.0).abs() < 1e-9);
}

#[test]
fn pixel_browser_exit_restores_cell_mouse_only_when_enabled() {
    let mut out = Vec::new();
    Mouse::release(&mut out, true, true);
    assert_eq!(out.as_slice(), b"\x1b[?1016l\x1b[?1006h");

    out.clear();
    Mouse::release(&mut out, true, false);
    assert_eq!(
        out.as_slice(),
        b"\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l"
    );
}

#[test]
fn pixel_reports_are_taken_as_pixels() {
    let mut panel = fitted(Protocol::Sixel, true);
    panel.mode = Mode::Driving;
    let at = panel.target.unwrap();
    let (ox, oy) = at.origin;
    panel.mouse(mouse(MouseEventKind::Moved, ox as u16, oy as u16));
    assert_eq!(
        panel.pending,
        vec![send::pointer(Pointer::TYPE_MOVE, 0.0, 0.0, 0)]
    );
}

#[test]
fn outside_the_picture_nothing_is_clicked_and_moves_coalesce() {
    let mut panel = fitted(Protocol::Kitty, false);
    assert_eq!(
        panel.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 1, 0)),
        Outcome::Stay
    );
    assert!(panel.pending.is_empty());
    panel.mode = Mode::Driving;
    for col in 10..20 {
        panel.mouse(mouse(MouseEventKind::Moved, col, 10));
    }
    assert_eq!(panel.pending.len(), 1);
    // Watching, the wheel scrolls nothing and says why.
    panel.mode = Mode::Watching;
    panel.pending.clear();
    panel.mouse(mouse(MouseEventKind::ScrollDown, 50, 10));
    assert!(panel.pending.is_empty());
    assert!(panel.note.is_some());
}

#[test]
fn a_drag_released_outside_the_picture_still_lets_go() {
    let mut panel = fitted(Protocol::Kitty, false);
    panel.mode = Mode::Driving;
    panel.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 50, 10));
    panel.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 99, 25));
    panel.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 99, 25));
    let (kind, x, y, _) = pointer(panel.pending.last().unwrap());
    assert_eq!(kind, Some(Pointer::TYPE_UP));
    assert!(x <= 999.0 && y <= 499.0);
}

#[test]
fn keys_go_to_the_page_with_their_modifiers_while_driving() {
    let mut panel = fitted(Protocol::Kitty, false);
    // Watching, keys are the panel's.
    assert_eq!(
        panel.key(key(KeyCode::Char('c'), KeyModifiers::NONE)),
        Outcome::Do(Command::Take)
    );
    assert_eq!(
        panel.key(key(KeyCode::Esc, KeyModifiers::NONE)),
        Outcome::Close
    );
    panel.mode = Mode::Driving;
    assert_eq!(
        panel.key(key(KeyCode::Esc, KeyModifiers::NONE)),
        Outcome::Stay
    );
    panel.key(key(KeyCode::Char('a'), KeyModifiers::CONTROL));
    let keys: Vec<_> = panel
        .pending
        .iter()
        .map(|input| match &input.kind {
            Some(Kind::Key(key)) => format!(
                "{}{}",
                if key.r#type.as_known() == Some(pb::browser_key::Type::TYPE_DOWN) {
                    "+"
                } else {
                    "-"
                },
                key.key
            ),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        keys,
        ["+Escape", "-Escape", "+Control", "+a", "-a", "-Control"]
    );
    assert_eq!(
        panel.key(key(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        Outcome::Do(Command::Release)
    );
    assert_eq!(
        panel.key(key(KeyCode::Char('n'), KeyModifiers::CONTROL)),
        Outcome::Close
    );
}

#[test]
fn browser_keys_become_browser_actions() {
    let mut panel = fitted(Protocol::Kitty, false);
    panel.mode = Mode::Driving;
    panel.key(key(KeyCode::Left, KeyModifiers::ALT));
    panel.key(key(KeyCode::F(5), KeyModifiers::NONE));
    panel.key(key(KeyCode::PageDown, KeyModifiers::CONTROL));
    panel.key(key(KeyCode::PageDown, KeyModifiers::CONTROL));
    assert_eq!(
        panel.pending,
        vec![
            send::history(pb::BrowserHistory::BROWSER_HISTORY_BACK),
            send::history(pb::BrowserHistory::BROWSER_HISTORY_RELOAD),
            send::select_tab("b".into()),
            send::select_tab("b".into()),
        ]
    );
    panel.pending.clear();
    panel.key(key(KeyCode::Char('l'), KeyModifiers::CONTROL));
    assert_eq!(
        panel.prompt,
        Some((Prompt::Address, "https://a.example/".into()))
    );
    panel.key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for c in "example.org".chars() {
        panel.key(key(KeyCode::Char(c), KeyModifiers::NONE));
    }
    panel.key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(panel.pending, vec![send::navigate("example.org".into())]);
    assert!(panel.prompt.is_none());
}

#[test]
fn a_typed_capital_carries_its_own_shift() {
    let keys = page_keys(key(KeyCode::Char('A'), KeyModifiers::SHIFT));
    assert_eq!(keys, vec![send::key(true, "A"), send::key(false, "A")]);
    let tab = page_keys(key(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(tab.len(), 4);
}
