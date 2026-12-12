//! What is on the phone's screen, as elements a model can name.
//!
//! `uiautomator dump` writes the accessibility tree of every window on the
//! screen as XML. Most of it is layout: frames inside frames with nothing to
//! read and nothing to press. What a model needs is the part a person would
//! point at — text, a described icon, something that can be tapped, ticked,
//! typed into or scrolled — each with a name it can hand back.
//!
//! The format is regular enough that a full XML parser buys nothing: one
//! `<node …>` per element, attributes double-quoted, entities escaped, nesting
//! by `</node>` or `/>`. Anything that does not look like that is skipped
//! rather than trusted.

use std::fmt::Write as _;

/// A rectangle in device pixels, as `bounds="[x0,y0][x1,y1]"` states it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Bounds {
    pub fn parse(s: &str) -> Option<Bounds> {
        let n: Vec<i32> = s
            .split(|c: char| !(c.is_ascii_digit() || c == '-'))
            .filter(|p| !p.is_empty())
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        match n[..] {
            [x0, y0, x1, y1] => Some(Bounds { x0, y0, x1, y1 }),
            _ => None,
        }
    }

    pub fn width(&self) -> i32 {
        self.x1 - self.x0
    }

    pub fn height(&self) -> i32 {
        self.y1 - self.y0
    }

    pub fn is_empty(&self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }

    pub fn center(&self) -> (i32, i32) {
        ((self.x0 + self.x1) / 2, (self.y0 + self.y1) / 2)
    }
}

/// One node of the dump, with the attributes anything here reads.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Node {
    pub depth: usize,
    pub text: String,
    pub desc: String,
    pub id: String,
    pub class: String,
    pub package: String,
    pub hint: String,
    pub bounds: Option<Bounds>,
    pub clickable: bool,
    pub long_clickable: bool,
    pub checkable: bool,
    pub checked: bool,
    pub enabled: bool,
    pub focusable: bool,
    pub focused: bool,
    pub scrollable: bool,
    pub selected: bool,
    pub password: bool,
}

impl Node {
    /// The class's last segment: `Button`, `EditText`, `ImageView`.
    pub fn role(&self) -> &str {
        self.class.rsplit('.').next().unwrap_or(&self.class)
    }

    pub fn editable(&self) -> bool {
        let role = self.role();
        role.contains("EditText") || role.contains("AutoCompleteTextView")
    }

    /// What a person would call it: its text, else its description, else the
    /// hint, else the last part of its resource id.
    pub fn label(&self) -> String {
        let pick = [&self.text, &self.desc, &self.hint]
            .into_iter()
            .map(|s| s.trim())
            .find(|s| !s.is_empty());
        match pick {
            Some(s) => s.to_string(),
            None => self
                .id
                .rsplit(['/', ':'])
                .next()
                .unwrap_or_default()
                .to_string(),
        }
    }

    /// Worth listing: something to read, or something to act on. Layout that
    /// is neither is left out, which is most of a dump.
    pub fn interesting(&self) -> bool {
        if self.bounds.is_none_or(|b| b.is_empty()) {
            return false;
        }
        !self.text.trim().is_empty()
            || !self.desc.trim().is_empty()
            || self.clickable
            || self.long_clickable
            || self.checkable
            || self.scrollable
            || self.editable()
    }
}

/// Every node in document order. Never fails: a dump this cannot read yields
/// what it could, and an empty one yields nothing.
pub fn parse(xml: &str) -> Vec<Node> {
    let mut nodes = Vec::new();
    let mut depth = 0usize;
    let mut rest = xml;
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        let Some(end) = tag_end(rest) else { break };
        let tag = &rest[..=end];
        rest = &rest[end + 1..];
        if tag.starts_with("</node") {
            depth = depth.saturating_sub(1);
            continue;
        }
        if !tag.starts_with("<node") {
            continue;
        }
        let closed = tag.ends_with("/>");
        nodes.push(node(tag, depth));
        if !closed {
            depth += 1;
        }
    }
    nodes
}

/// The `>` that ends a tag, skipping any inside a quoted attribute value. The
/// dump escapes them, but a value is not the place to be trusting that.
fn tag_end(s: &str) -> Option<usize> {
    let mut quoted = false;
    for (i, c) in s.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '>' if !quoted => return Some(i),
            _ => {}
        }
    }
    None
}

fn node(tag: &str, depth: usize) -> Node {
    let mut n = Node {
        depth,
        enabled: true,
        ..Node::default()
    };
    for (key, value) in attributes(tag) {
        let yes = value == "true";
        match key {
            "text" => n.text = value,
            "content-desc" => n.desc = value,
            "resource-id" => n.id = value,
            "class" => n.class = value,
            "package" => n.package = value,
            "hint" => n.hint = value,
            "bounds" => n.bounds = Bounds::parse(&value),
            "clickable" => n.clickable = yes,
            "long-clickable" => n.long_clickable = yes,
            "checkable" => n.checkable = yes,
            "checked" => n.checked = yes,
            "enabled" => n.enabled = yes,
            "focusable" => n.focusable = yes,
            "focused" => n.focused = yes,
            "scrollable" => n.scrollable = yes,
            "selected" => n.selected = yes,
            "password" => n.password = yes,
            _ => {}
        }
    }
    n
}

fn attributes(tag: &str) -> Vec<(&str, String)> {
    let mut out = Vec::new();
    let mut rest = tag;
    while let Some(eq) = rest.find("=\"") {
        let key = rest[..eq]
            .rsplit(|c: char| c.is_whitespace())
            .next()
            .unwrap_or_default();
        let after = &rest[eq + 2..];
        let Some(close) = after.find('"') else { break };
        out.push((key, unescape(&after[..close])));
        rest = &after[close + 1..];
    }
    out
}

pub fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest.find(';').filter(|&i| i <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// An element as handed to the model: a ref it can name, and enough to choose.
#[derive(Debug, Clone, PartialEq)]
pub struct Element {
    pub r#ref: String,
    pub node: Node,
}

/// The longest list one read returns. A screen with more than this is a list
/// worth scrolling, not a list worth reading whole.
pub const MOST: usize = 200;

/// The interesting nodes, numbered under `generation` so a ref from an older
/// read is recognisably old.
pub fn elements(nodes: &[Node], generation: u64) -> Vec<Element> {
    nodes
        .iter()
        .filter(|n| n.interesting())
        .take(MOST)
        .enumerate()
        .map(|(i, n)| Element {
            r#ref: format!("p{generation}_{}", i + 1),
            node: n.clone(),
        })
        .collect()
}

/// One line per element, indented under the listed elements it is inside —
/// not by its depth in the dump, where a dozen layout frames between two
/// listed elements would push the second off the right edge.
pub fn describe(elements: &[Element]) -> String {
    let mut out = String::new();
    let mut open: Vec<usize> = Vec::new();
    for e in elements {
        let n = &e.node;
        while open.last().is_some_and(|&d| d >= n.depth) {
            open.pop();
        }
        let indent = "  ".repeat(open.len().min(8));
        open.push(n.depth);
        let _ = write!(out, "{indent}{} {}", e.r#ref, n.role());
        let label = n.label();
        if !label.is_empty() {
            let shown: String = label.chars().take(120).collect();
            let more = if label.chars().count() > 120 {
                "…"
            } else {
                ""
            };
            let _ = write!(out, " {:?}", format!("{shown}{more}"));
        }
        if n.editable() && !n.hint.is_empty() && n.hint != label {
            let _ = write!(out, " hint={:?}", n.hint);
        }
        let mut states = Vec::new();
        if n.editable() {
            states.push("editable");
        }
        if n.password {
            states.push("password");
        }
        if n.clickable && !n.editable() {
            states.push("tappable");
        }
        if n.long_clickable {
            states.push("long-pressable");
        }
        if n.checkable {
            states.push(if n.checked { "checked" } else { "unchecked" });
        }
        if n.scrollable {
            states.push("scrollable");
        }
        if n.focused {
            states.push("focused");
        }
        if n.selected {
            states.push("selected");
        }
        if !n.enabled {
            states.push("disabled");
        }
        if !states.is_empty() {
            let _ = write!(out, " [{}]", states.join(", "));
        }
        out.push('\n');
    }
    out
}

/// The package most of the screen belongs to: the first non-system package
/// among the top-level windows, else the first package at all.
pub fn foreground(nodes: &[Node]) -> Option<&str> {
    let roots = nodes
        .iter()
        .filter(|n| n.depth == 0 && !n.package.is_empty());
    let mut first = None;
    for n in roots {
        first.get_or_insert(n.package.as_str());
        if n.package != "com.android.systemui" {
            return Some(&n.package);
        }
    }
    first
}
