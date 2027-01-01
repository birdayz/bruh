//! Golden frames: what each scene looks like, text and colours, at two
//! sizes and on every kind of terminal the renderer adapts to. A change to
//! the chrome, a role's colour or the light and reduced-colour mappings
//! shows up as a diff of these files in review.
//!
//! Regenerate with `BRUH_UPDATE_SNAPSHOTS=1 cargo test -p
//! bruh-tui-fullscreen-tachyonfx snapshots`, then read the diff.

use std::fmt::Write as _;
use std::path::PathBuf;

use bruh_proto::pb;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::style::{Color, Modifier};

use super::{app, assistant, key, user};
use crate::app::App;
use crate::theme::{Depth, Kind, Output};

const SCENES: [&str; 3] = ["conversation", "keys", "empty"];

fn entry(kind: pb::entry::Kind) -> pb::Entry {
    pb::Entry {
        kind: Some(kind),
        ..Default::default()
    }
}

fn scene(name: &str) -> App {
    let mut app = app();
    match name {
        "conversation" => app.load(
            &[
                user("Why does the build fail on macOS?"),
                entry(
                    pb::Reasoning {
                        text: "The linker flags differ.".into(),
                        ..Default::default()
                    }
                    .into(),
                ),
                entry(
                    pb::ToolCall {
                        id: "call-1".into(),
                        name: "bash".into(),
                        args: "cargo build".into(),
                        ..Default::default()
                    }
                    .into(),
                ),
                entry(
                    pb::ToolResult {
                        id: "call-1".into(),
                        output: "error: linking with `cc` failed".into(),
                        ..Default::default()
                    }
                    .into(),
                ),
                assistant(
                    "## Cause\n\nThe `-z` flag is **GNU only**; see [ld64](https://example.test/ld64).\n\n\
                     - drop it on macOS\n- keep it on Linux\n\n\
                     ```rust\nfn main() {\n    println!(\"linked\");\n}\n```",
                ),
            ],
            1,
        ),
        "keys" => {
            app.load(&[user("hello"), assistant("A reply.")], 1);
            app.event(key(crossterm::event::KeyCode::F(1)));
            app.open_overlay(Box::new(bruh_tui::overlays::Help::open(
                crate::commands::help(&[]),
            )));
        }
        "empty" => app.load(&[], 0),
        other => panic!("no scene {other}"),
    }
    app
}

fn frame(name: &str, output: Output, width: u16, height: u16) -> Buffer {
    let mut app = scene(name);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    // Scroll positions and panel sizes settle on the first frame, effects
    // (a panel's fade) over the next few: the golden frame is the settled one.
    let mut frames = 0;
    loop {
        terminal
            .draw(|frame| {
                app.draw(frame);
                output.apply(frame.buffer_mut());
            })
            .unwrap();
        frames += 1;
        if frames >= 2 && !app.animating() {
            break;
        }
        assert!(frames < 200, "{name}: still animating after 4 s");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    terminal.backend().buffer().clone()
}

fn colour(c: Color) -> String {
    match c {
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Indexed(i) => format!("@{i}"),
        other => format!("{other:?}"),
    }
}

fn style(cell: &Cell) -> String {
    let mut s = format!("{} on {}", colour(cell.fg), colour(cell.bg));
    for (m, name) in [
        (Modifier::BOLD, "bold"),
        (Modifier::DIM, "dim"),
        (Modifier::ITALIC, "italic"),
        (Modifier::UNDERLINED, "underlined"),
        (Modifier::REVERSED, "reversed"),
        (Modifier::CROSSED_OUT, "crossed"),
    ] {
        if cell.modifier.contains(m) {
            s.push(' ');
            s.push_str(name);
        }
    }
    s
}

/// The screen's text, then each row's runs of one style.
fn text(buf: &Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out = out.trim_end().to_string();
        out.push('\n');
    }
    out.push_str("--- styles\n");
    for y in 0..buf.area.height {
        let mut x = 0;
        while x < buf.area.width {
            let s = style(&buf[(x, y)]);
            let start = x;
            while x < buf.area.width && style(&buf[(x, y)]) == s {
                x += 1;
            }
            if s != "Reset on Reset" {
                let _ = writeln!(out, "{y:>2} {start:>3}..{x:<3} {s}");
            }
        }
    }
    out
}

fn check(file: &str, actual: String) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src/tests/snapshots")
        .join(format!("{file}.txt"));
    if std::env::var_os("BRUH_UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_default();
    if expected != actual {
        let line = expected
            .lines()
            .zip(actual.lines())
            .position(|(a, b)| a != b)
            .unwrap_or(expected.lines().count().min(actual.lines().count()));
        panic!(
            "{file} differs from {} at line {}:\n  expected: {:?}\n  actual:   {:?}\n\
             BRUH_UPDATE_SNAPSHOTS=1 rewrites it; review the diff.",
            path.display(),
            line + 1,
            expected.lines().nth(line).unwrap_or("<end>"),
            actual.lines().nth(line).unwrap_or("<end>"),
        );
    }
}

const DARK: Output = Output {
    kind: Kind::Dark,
    depth: Depth::TrueColor,
    kept: &[],
};

fn name(output: Output) -> String {
    let depth = match output.depth {
        Depth::TrueColor => "truecolor",
        Depth::Ansi256 => "256",
        Depth::Ansi16 => "16",
        Depth::None => "no-color",
    };
    format!("{}-{depth}", format!("{:?}", output.kind).to_lowercase())
}

#[test]
fn every_scene_at_two_sizes() {
    for scene in SCENES {
        for (w, h) in [(80, 24), (120, 32)] {
            check(
                &format!("{scene}-{}-{w}x{h}", name(DARK)),
                text(&frame(scene, DARK, w, h)),
            );
        }
    }
}

#[test]
fn the_conversation_on_every_kind_of_terminal() {
    for kind in [Kind::Dark, Kind::Light] {
        for depth in [Depth::TrueColor, Depth::Ansi256, Depth::Ansi16, Depth::None] {
            let output = Output {
                kind,
                depth,
                kept: &[],
            };
            if output == DARK {
                continue;
            }
            for scene in ["conversation", "keys"] {
                check(
                    &format!("{scene}-{}-80x24", name(output)),
                    text(&frame(scene, output, 80, 24)),
                );
            }
        }
    }
}

#[test]
fn reduced_colour_frames_stay_in_their_palette() {
    for scene in SCENES {
        let none = frame(
            scene,
            Output {
                kind: Kind::Dark,
                depth: Depth::None,
                kept: &[],
            },
            80,
            24,
        );
        assert!(
            none.content
                .iter()
                .all(|c| c.fg == Color::Reset && c.bg == Color::Reset),
            "{scene}: no colour at all under NO_COLOR"
        );
        for kind in [Kind::Dark, Kind::Light] {
            let sixteen = frame(
                scene,
                Output {
                    kind,
                    depth: Depth::Ansi16,
                    kept: &[],
                },
                80,
                24,
            );
            let named = |c: Color| !matches!(c, Color::Rgb(..) | Color::Indexed(..));
            assert!(
                sixteen.content.iter().all(|c| named(c.fg) && named(c.bg)),
                "{scene}: only the 16 named colours"
            );
            let cube = frame(
                scene,
                Output {
                    kind,
                    depth: Depth::Ansi256,
                    kept: &[],
                },
                80,
                24,
            );
            assert!(
                cube.content
                    .iter()
                    .all(|c| !matches!(c.fg, Color::Rgb(..)) && !matches!(c.bg, Color::Rgb(..))),
                "{scene}: no 24-bit colour in 256"
            );
        }
    }
}

#[test]
fn tiny_and_odd_sizes_never_panic() {
    for scene in SCENES {
        for depth in [Depth::TrueColor, Depth::Ansi16, Depth::None] {
            for (w, h) in [(1, 1), (2, 2), (20, 5), (39, 11), (81, 25), (300, 80)] {
                frame(
                    scene,
                    Output {
                        kind: Kind::Light,
                        depth,
                        kept: &[],
                    },
                    w,
                    h,
                );
            }
        }
    }
}
