//! Terminal window/tab title, independent of transcript rendering.

use std::io::{Result, Write};

pub(crate) struct Title<W: Write> {
    writer: W,
    saved: bool,
    current: Option<String>,
}

impl<W: Write> Title<W> {
    pub(crate) fn new(writer: W) -> Self {
        Self {
            writer,
            saved: false,
            current: None,
        }
    }

    pub(crate) fn set(&mut self, name: Option<&str>) -> Result<()> {
        // Metadata is external input. Never let it terminate OSC or inject
        // terminal commands, even if it bypassed normal name validation.
        let title = name.map_or_else(
            || "bruh".to_owned(),
            |name| {
                let name: String = name.chars().filter(|c| !c.is_control()).collect();
                format!("{name} - bruh")
            },
        );
        if self.current.as_ref() == Some(&title) {
            return Ok(());
        }
        if !self.saved {
            self.writer.write_all(b"\x1b[22;2t")?;
            self.saved = true;
        }
        write!(self.writer, "\x1b]2;{title}\x07")?;
        self.writer.flush()?;
        self.current = Some(title);
        Ok(())
    }
}

impl<W: Write> Drop for Title<W> {
    fn drop(&mut self) {
        if self.saved {
            let _ = self.writer.write_all(b"\x1b[23;2t");
            let _ = self.writer.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_only_when_changed_and_restores_on_drop() {
        let mut output = Vec::new();
        {
            let mut title = Title::new(&mut output);
            title.set(None).unwrap();
            title.set(None).unwrap();
            title.set(Some("調査 👩‍💻")).unwrap();
            title.set(Some("調査 👩‍💻")).unwrap();
            title.set(None).unwrap();
        }
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "\x1b[22;2t\x1b]2;bruh\x07\x1b]2;調査 👩‍💻 - bruh\x07\x1b]2;bruh\x07\x1b[23;2t"
        );
    }

    #[test]
    fn strips_control_characters_from_metadata() {
        let mut output = Vec::new();
        {
            let mut title = Title::new(&mut output);
            title.set(Some("a\x07\x1b\n\r\u{009c}b")).unwrap();
        }
        assert_eq!(output, b"\x1b[22;2t\x1b]2;ab - bruh\x07\x1b[23;2t");
    }

    #[test]
    fn unused_title_does_not_touch_terminal() {
        let mut output = Vec::new();
        drop(Title::new(&mut output));
        assert!(output.is_empty());
    }
}
