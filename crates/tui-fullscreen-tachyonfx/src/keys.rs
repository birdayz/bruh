//! Terminal input from the first moment: what was typed while the terminal
//! was asked for its background, then the shared reader, less a reply to that
//! question that comes too late to be one.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

/// How long after the start a late reply is still looked for.
const LATE: Duration = Duration::from_secs(10);

pub struct Keys {
    pub reader: bruh_tui::Keys,
    ready: VecDeque<Event>,
    late: Option<(Instant, LateReply)>,
}

impl Keys {
    /// Read after `early`; with `late`, drop the reply should it still come.
    pub fn start(early: Vec<Event>, late: bool) -> Self {
        Self {
            reader: bruh_tui::Keys::start(),
            ready: early.into(),
            late: late.then(|| (Instant::now() + LATE, LateReply::default())),
        }
    }

    pub async fn read_event(&mut self) -> Option<std::io::Result<Event>> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Some(Ok(event));
            }
            let event = match self.reader.read_event().await {
                Some(Ok(event)) => event,
                end => return end,
            };
            match &mut self.late {
                Some((_, reply)) => reply.pass(event, &mut self.ready),
                None => self.ready.push_back(event),
            }
            if let Some((until, reply)) = &self.late
                && (reply.ended || (Instant::now() > *until && reply.held.is_empty()))
            {
                self.late = None;
            }
        }
    }

    /// Discard what has been typed but not read.
    pub fn drain(&mut self) {
        self.ready.clear();
        // A reader that ended says so again at the next read.
        let _ = self.reader.drain();
    }
}

/// `ESC ] 11 ; rgb:1e1e/2020/2a2a ST` as the key reader reports it: Alt-],
/// then a key for every character. Over a slow link, or through GNU screen,
/// which answers the DA1 query itself, it arrives after the wait for it.
#[derive(Default)]
struct LateReply {
    /// Keys that may be its start.
    held: Vec<Event>,
    ended: bool,
}

impl LateReply {
    /// Pass `event` on, unless it belongs to the reply.
    fn pass(&mut self, event: Event, out: &mut VecDeque<Event>) {
        let Event::Key(key) = event else {
            out.push_back(event);
            return;
        };
        const START: [char; 4] = [']', '1', '1', ';'];
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if let Some(expected) = START.get(self.held.len()) {
            if key.code == KeyCode::Char(*expected) && alt == self.held.is_empty() {
                self.held.push(event);
            } else {
                out.extend(self.held.drain(..));
                out.push_back(event);
            }
            return;
        }
        match key.code {
            KeyCode::Char(c) if !alt && (c.is_ascii_hexdigit() || "rgba:/".contains(c)) => {
                // BEL, its other end, is Ctrl-G.
                self.ended = key.modifiers.contains(KeyModifiers::CONTROL);
            }
            _ => {
                self.ended = true;
                if !(alt && key.code == KeyCode::Char('\\')) {
                    out.push_back(event);
                }
            }
        }
    }
}

/// The keys in `bytes`, which also hold the terminal's replies: as the key
/// reader would report them, escape sequences left out.
pub fn typed(bytes: &[u8]) -> Vec<Event> {
    let text = String::from_utf8_lossy(bytes);
    let mut chars = text.chars();
    let mut keys = Vec::new();
    while let Some(c) = chars.next() {
        let (code, modifiers) = match c {
            '\x1b' => {
                match chars.next() {
                    Some('[') => {
                        chars.find(|c| ('@'..='~').contains(c));
                    }
                    // F1 to F4, and arrows in application mode.
                    Some('O') => {
                        chars.next();
                    }
                    // Ended by BEL or ESC \, whose \ is left.
                    Some(']') if chars.find(|c| matches!(c, '\x07' | '\x1b')) == Some('\x1b') => {
                        chars.next();
                    }
                    _ => {}
                }
                continue;
            }
            '\r' => (KeyCode::Enter, KeyModifiers::NONE),
            '\t' => (KeyCode::Tab, KeyModifiers::NONE),
            '\x7f' => (KeyCode::Backspace, KeyModifiers::NONE),
            '\x01'..='\x1a' => (
                KeyCode::Char(char::from(c as u8 - 1 + b'a')),
                KeyModifiers::CONTROL,
            ),
            c if c.is_control() || c == char::REPLACEMENT_CHARACTER => continue,
            c => (KeyCode::Char(c), KeyModifiers::NONE),
        };
        keys.push(Event::Key(KeyEvent::new(code, modifiers)));
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), modifiers))
    }

    fn passed(events: impl IntoIterator<Item = Event>) -> (String, bool) {
        let (mut reply, mut out) = (LateReply::default(), VecDeque::new());
        for event in events {
            if reply.ended {
                out.push_back(event);
            } else {
                reply.pass(event, &mut out);
            }
        }
        let text = out
            .into_iter()
            .filter_map(|event| match event {
                Event::Key(key) => key.code.as_char(),
                _ => None,
            })
            .collect();
        (text, reply.ended)
    }

    #[test]
    fn a_late_background_reply_is_not_typed() {
        let none = KeyModifiers::NONE;
        let body = "11;rgb:1010/20ab/3c3c".chars().map(|c| key(c, none));
        for end in [
            key('\\', KeyModifiers::ALT),
            key('g', KeyModifiers::CONTROL),
        ] {
            let events = [key('a', none), key(']', KeyModifiers::ALT)]
                .into_iter()
                .chain(body.clone())
                .chain([end, key('b', none)]);
            assert_eq!(passed(events), ("ab".into(), true));
        }
        // What only starts like one is the human's.
        let events = [key(']', KeyModifiers::ALT), key('1', none), key('x', none)];
        assert_eq!(passed(events), ("]1x".into(), false));
    }

    #[test]
    fn keys_typed_around_the_replies_are_kept() {
        let typed = typed("h\x1bOPé\x1b]11;rgb:10/10/10\x1b\\l\x1b[?62;22clo\x7f\r\x03".as_bytes());
        let codes: Vec<_> = typed
            .iter()
            .map(|event| match event {
                Event::Key(key) => (key.code, key.modifiers),
                _ => unreachable!(),
            })
            .collect();
        let none = KeyModifiers::NONE;
        assert_eq!(
            codes,
            [
                (KeyCode::Char('h'), none),
                (KeyCode::Char('é'), none),
                (KeyCode::Char('l'), none),
                (KeyCode::Char('l'), none),
                (KeyCode::Char('o'), none),
                (KeyCode::Backspace, none),
                (KeyCode::Enter, none),
                (KeyCode::Char('c'), KeyModifiers::CONTROL),
            ]
        );
    }
}
