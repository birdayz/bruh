use super::*;

fn caps(protocol: Protocol, pixel_mouse: bool) -> Caps {
    Caps {
        protocol,
        pixel_mouse,
        cell: Some((10, 20)),
    }
}

fn status(human: bool) -> page::Status {
    page::Status {
        agent: "root".into(),
        running: true,
        viewport: (1000, 500),
        tabs: vec![
            page::Tab {
                id: "a".into(),
                url: "https://a.example/".into(),
                title: "A".into(),
            },
            page::Tab {
                id: "b".into(),
                url: "https://b.example/".into(),
                title: "B".into(),
            },
        ],
        active_tab: Some("a".into()),
        human,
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
    let page::Input::Pointer { kind, x, y, button } = panel.pending[1].clone() else {
        panic!("{:?}", panel.pending);
    };
    assert_eq!((kind, button), (page::Pointer::Down, 0));
    assert!((x - (505.0 - 40.0) / 920.0 * 1000.0).abs() < 1e-9);
    assert!((y - (270.0 - 40.0) / 460.0 * 500.0).abs() < 1e-9);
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
        vec![page::Input::Pointer {
            kind: page::Pointer::Move,
            x: 0.0,
            y: 0.0,
            button: 0,
        }]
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
    let last = panel.pending.last().unwrap().clone();
    let page::Input::Pointer { kind, x, y, .. } = last else {
        panic!();
    };
    assert_eq!(kind, page::Pointer::Up);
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
        .map(|input| match input {
            page::Input::Key { down, key } => format!("{}{key}", if *down { "+" } else { "-" }),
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
            page::Input::Back,
            page::Input::Reload,
            page::Input::SelectTab("b".into()),
            page::Input::SelectTab("b".into()),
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
    assert_eq!(
        panel.pending,
        vec![page::Input::Navigate("example.org".into())]
    );
    assert!(panel.prompt.is_none());
}

#[test]
fn a_typed_capital_carries_its_own_shift() {
    let keys = page_keys(key(KeyCode::Char('A'), KeyModifiers::SHIFT));
    assert_eq!(
        keys,
        vec![
            page::Input::Key {
                down: true,
                key: "A".into()
            },
            page::Input::Key {
                down: false,
                key: "A".into()
            },
        ]
    );
    let tab = page_keys(key(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert_eq!(tab.len(), 4);
}
