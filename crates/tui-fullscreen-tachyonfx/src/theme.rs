//! Colours. Tokyo Night's, the default colour scheme's, so the chrome
//! matches the code highlighted inside it.
//!
//! Everything is drawn with these dark, 24-bit values. [`Output`] then
//! adapts each finished frame (and the rows written to scrollback on exit)
//! to the terminal: a light background gets every colour with its
//! lightness turned around (hue and chroma kept, so fades still run between
//! the same roles), and a terminal with fewer colours gets the nearest it
//! has, or reverse video where colour was all that marked a cell.

use std::sync::OnceLock;

use ratatui::buffer::{Buffer, Cell};
use ratatui::style::{Color, Modifier, Style};

/// What a cell fades in from: about the terminal's own background.
pub const BG: Color = Color::Rgb(26, 27, 38);
/// The composer and the human's messages.
pub const PANEL: Color = Color::Rgb(36, 40, 59);
/// Tool calls: a card a shade above the page.
pub const CARD: Color = Color::Rgb(30, 33, 48);
/// Fenced code in a message.
pub const CODE: Color = Color::Rgb(32, 35, 52);
/// The focused block, in the transcript's focus.
pub const FOCUS: Color = Color::Rgb(41, 46, 66);
/// Selected text.
pub const SELECT: Color = Color::Rgb(51, 70, 124);
/// A flash: where a focus or a copy lands.
pub const FLASH: Color = Color::Rgb(70, 86, 140);

pub const ACCENT: Color = Color::Rgb(122, 162, 247);
pub const USER: Color = Color::Rgb(187, 154, 247);
pub const OK: Color = Color::Rgb(158, 206, 106);
pub const ERR: Color = Color::Rgb(247, 118, 142);
pub const WARN: Color = Color::Rgb(224, 175, 104);
pub const CYAN: Color = Color::Rgb(125, 207, 255);
pub const TEXT: Color = Color::Rgb(192, 202, 245);
/// Secondary text.
pub const MUTED: Color = Color::Rgb(154, 165, 206);
/// Metadata that still has to be read.
pub const DIM: Color = Color::Rgb(125, 137, 176);
/// Rules, rails and other marks nobody reads.
pub const RULE: Color = Color::Rgb(86, 95, 137);
/// Text on a selection.
pub const BRIGHT: Color = Color::Rgb(224, 230, 255);
/// Text on a coloured pill.
pub const INK: Color = Color::Rgb(26, 27, 38);

/// `colour` at `t` (0..=1) of the way from `from`.
pub fn mix(from: Color, colour: Color, t: f32) -> Color {
    match (from, colour) {
        (Color::Rgb(r0, g0, b0), Color::Rgb(r1, g1, b1)) => {
            let lerp = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t.clamp(0.0, 1.0)) as u8;
            Color::Rgb(lerp(r0, r1), lerp(g0, g1), lerp(b0, b1))
        }
        _ => colour,
    }
}

/// Which way the terminal's background is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Dark,
    Light,
}

/// The colours the terminal can show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Depth {
    /// `NO_COLOR` or `TERM=dumb`: bold, dim and reverse video only.
    None,
    /// The terminal's 16 named colours, which its theme chooses.
    Ansi16,
    /// The 6×6×6 cube and the grey ramp (16–255; 0–15 are themed).
    Ansi256,
    #[default]
    TrueColor,
}

/// What frames are adapted to: the terminal this process draws on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub kind: Kind,
    pub depth: Depth,
    /// Colours the user configured (`palette`), drawn as written: a light
    /// page does not turn them around, only fewer colours approximate them.
    pub kept: &'static [[u8; 3]],
}

static OUTPUT: OnceLock<Output> = OnceLock::new();

/// The terminal's, once [`set_output`] has detected it; dark and 24-bit
/// before that.
pub fn output() -> Output {
    OUTPUT.get().copied().unwrap_or_default()
}

/// Detected once per process, before the first frame.
pub fn set_output(output: Output) {
    let _ = OUTPUT.set(output);
}

/// Every role this renderer draws its chrome with.
const ROLES: [Color; 19] = [
    BG, PANEL, CARD, CODE, FOCUS, SELECT, FLASH, ACCENT, USER, OK, ERR, WARN, CYAN, TEXT, MUTED,
    DIM, RULE, BRIGHT, INK,
];

/// The configured colours to draw as written: a cell keeps no record of
/// where its colour came from, so one equal to a built-in role is left to
/// turn with that role rather than keep the role dark on a light page.
pub fn kept(mut configured: Vec<[u8; 3]>) -> Vec<[u8; 3]> {
    configured.retain(|c| !ROLES.iter().any(|r| rgb(*r) == *c));
    configured
}

/// The colour depth, in order of authority: `BRUH_COLORS` (`truecolor`,
/// `256`, `16`, `none`), the configured `tui.colors`, `NO_COLOR`,
/// `TERM=dumb`, `COLORTERM`, terminals known to have 24-bit colour, `TERM`.
/// Anything unknown is 16 colours.
pub fn depth_from(get: impl Fn(&str) -> Option<String>, configured: Option<Depth>) -> Depth {
    let set = |k: &str| get(k).filter(|v| !v.is_empty());
    match set("BRUH_COLORS").as_deref() {
        Some("truecolor" | "24bit") => return Depth::TrueColor,
        Some("256") => return Depth::Ansi256,
        Some("16") => return Depth::Ansi16,
        Some("none" | "0") => return Depth::None,
        _ => {}
    }
    if let Some(depth) = configured {
        return depth;
    }
    if set("NO_COLOR").is_some() {
        return Depth::None;
    }
    let term = set("TERM").unwrap_or_default();
    if term == "dumb" {
        return Depth::None;
    }
    if set("COLORTERM").is_some_and(|c| matches!(c.as_str(), "truecolor" | "24bit")) {
        return Depth::TrueColor;
    }
    if ["truecolor", "24bit", "direct"].iter().any(|t| term.contains(t))
        || ["foot", "xterm-kitty", "alacritty", "wezterm", "xterm-ghostty"]
            .iter()
            .any(|t| term.starts_with(t))
    {
        return Depth::TrueColor;
    }
    let program = set("TERM_PROGRAM").unwrap_or_default();
    if matches!(
        program.as_str(),
        "iTerm.app" | "WezTerm" | "vscode" | "ghostty" | "Hyper"
    ) || set("WT_SESSION").is_some()
    {
        return Depth::TrueColor;
    }
    if term.contains("256") || program == "Apple_Terminal" {
        return Depth::Ansi256;
    }
    Depth::Ansi16
}

/// Dark or light: `BRUH_THEME` (`dark`, `light`; anything else is `auto`),
/// then the configured `tui.theme`, then the background the terminal
/// reported (OSC 11), then `COLORFGBG`, then dark.
pub fn kind_from(
    get: impl Fn(&str) -> Option<String>,
    configured: Option<Kind>,
    background: Option<[u8; 3]>,
) -> Kind {
    match get("BRUH_THEME").as_deref() {
        Some("dark") => return Kind::Dark,
        Some("light") => return Kind::Light,
        _ => {}
    }
    if let Some(kind) = configured {
        return kind;
    }
    if let Some(rgb) = background {
        return if luminance(rgb) > 0.18 {
            Kind::Light
        } else {
            Kind::Dark
        };
    }
    // `fg;bg` or `fg;default;bg`, in ANSI colour numbers (rxvt, Konsole).
    match get("COLORFGBG")
        .and_then(|v| v.rsplit(';').next().and_then(|b| b.trim().parse::<u8>().ok()))
    {
        Some(7 | 9..=15) => Kind::Light,
        _ => Kind::Dark,
    }
}

/// The colour of an OSC 11 reply such as `ESC ] 11 ; rgb:1e1e/2020/2a2a BEL`
/// (ST-terminated too).
pub fn parse_osc11(buf: &[u8]) -> Option<[u8; 3]> {
    const PREFIX: &[u8] = b"\x1b]11;";
    let start = buf.windows(PREFIX.len()).position(|w| w == PREFIX)? + PREFIX.len();
    let rest = &buf[start..];
    let end = rest.iter().position(|&b| b == 0x07 || b == 0x1b)?;
    let body = std::str::from_utf8(&rest[..end]).ok()?;
    let body = body
        .strip_prefix("rgb:")
        .or_else(|| body.strip_prefix("rgba:"))?;
    // One to four hex digits a component, scaled to eight bits.
    let component = |s: &str| -> Option<u8> {
        if s.is_empty() || s.len() > 4 {
            return None;
        }
        let v = u32::from_str_radix(s, 16).ok()?;
        let max = (1u32 << (4 * s.len())) - 1;
        Some(((v * 255 + max / 2) / max) as u8)
    };
    let mut parts = body.split('/').map(component);
    Some([parts.next()??, parts.next()??, parts.next()??])
}

/// Whether `buf` holds a whole DA1 reply (`ESC [ ? … c`): every terminal
/// answers it, so it ends the wait for an OSC 11 reply that may never come.
pub fn has_da1_reply(buf: &[u8]) -> bool {
    let mut from = 0;
    while let Some(i) = buf[from..].windows(3).position(|w| w == b"\x1b[?") {
        let rest = &buf[from + i + 3..];
        match rest.iter().position(|b| !(b.is_ascii_digit() || *b == b';')) {
            Some(p) if rest[p] == b'c' => return true,
            _ => from += i + 3,
        }
    }
    false
}

impl Output {
    /// Every cell of a finished frame, adapted to this terminal.
    pub fn apply(&self, buf: &mut Buffer) {
        if self.unchanged() {
            return;
        }
        for cell in buf.content.iter_mut() {
            self.cell(cell);
        }
    }

    /// A style written straight to the terminal (scrollback on exit).
    pub fn style(&self, style: Style) -> Style {
        if self.unchanged() {
            return style;
        }
        let mut cell = Cell::default();
        cell.set_style(style);
        self.cell(&mut cell);
        Style {
            fg: style.fg.map(|_| cell.fg),
            bg: style.bg.map(|_| cell.bg),
            add_modifier: cell.modifier,
            ..style
        }
    }

    /// Dark and 24-bit: frames are drawn for that.
    fn unchanged(&self) -> bool {
        self.kind == Kind::Dark && self.depth == Depth::TrueColor
    }

    fn cell(&self, cell: &mut Cell) {
        if self.depth == Depth::None {
            // Colour alone marked a selection, a flash or a pill.
            if self.marks(cell.bg) {
                cell.modifier.insert(Modifier::REVERSED);
                cell.modifier.remove(Modifier::DIM);
            }
            cell.fg = Color::Reset;
            cell.bg = Color::Reset;
            return;
        }
        let on_colour = self.depth == Depth::Ansi16 && self.marks(cell.bg);
        cell.fg = self.colour(cell.fg, false, on_colour);
        cell.bg = self.colour(cell.bg, true, false);
    }

    /// Whether a background stands out from the page rather than tinting it.
    fn marks(&self, bg: Color) -> bool {
        match bg {
            Color::Reset => false,
            Color::Rgb(r, g, b) => Lab::of([r, g, b]).distance(Lab::of(rgb(BG))) > NEAR_PAGE,
            _ => true,
        }
    }

    fn colour(&self, colour: Color, background: bool, on_colour: bool) -> Color {
        let Color::Rgb(r, g, b) = colour else {
            return colour;
        };
        let mut lab = Lab::of([r, g, b]);
        if self.kind == Kind::Light && !self.kept.contains(&[r, g, b]) {
            lab = lab.turned();
        }
        match self.depth {
            Depth::TrueColor => {
                let [r, g, b] = lab.rgb();
                Color::Rgb(r, g, b)
            }
            Depth::Ansi256 => Color::Indexed(ansi256(lab.rgb())),
            Depth::Ansi16 => self.ansi16(lab, background, on_colour),
            Depth::None => Color::Reset,
        }
    }

    /// The named colour a role falls back to: the terminal's own text or
    /// background near the page's, a grey by contrast, else the hue.
    fn ansi16(&self, lab: Lab, background: bool, on_colour: bool) -> Color {
        let light = self.kind == Kind::Light;
        let mut page = Lab::of(rgb(BG));
        if light {
            page = page.turned();
        }
        if lab.distance(page) <= NEAR_PAGE {
            // Ink on a pill reads in the terminal's black on a dark page.
            return if on_colour && !light {
                Color::Black
            } else {
                Color::Reset
            };
        }
        // Tokyo Night's greys are tinted blue; its colours are far more so.
        if lab.chroma() < 0.07 {
            return match (background, light) {
                (true, false) => Color::DarkGray,
                (true, true) => Color::Gray,
                (false, _) if (lab.l - page.l).abs() > 0.45 => Color::Reset,
                (false, _) => Color::DarkGray,
            };
        }
        const HUES: [(f32, Color, Color); 6] = [
            (25.0, Color::Red, Color::LightRed),
            (95.0, Color::Yellow, Color::LightYellow),
            (145.0, Color::Green, Color::LightGreen),
            (210.0, Color::Cyan, Color::LightCyan),
            (265.0, Color::Blue, Color::LightBlue),
            (320.0, Color::Magenta, Color::LightMagenta),
        ];
        let hue = lab.b.atan2(lab.a).to_degrees().rem_euclid(360.0);
        let apart = |h: f32| {
            let d = (hue - h).abs();
            d.min(360.0 - d)
        };
        let (_, normal, bright) = HUES
            .iter()
            .min_by(|x, y| apart(x.0).total_cmp(&apart(y.0)))
            .copied()
            .unwrap_or(HUES[0]);
        // Bright text on a dark page and bright fills under dark text on a
        // light one; the normal colours otherwise.
        if background == light { bright } else { normal }
    }
}

/// How close (in Oklab) a colour is to the page to count as a tint of it:
/// the composer, a card or the focus, but not a selection or a pill.
const NEAR_PAGE: f32 = 0.1;

fn rgb(colour: Color) -> [u8; 3] {
    match colour {
        Color::Rgb(r, g, b) => [r, g, b],
        _ => [0, 0, 0],
    }
}

fn linear(c: u8) -> f32 {
    let c = c as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn encoded(c: f32) -> u8 {
    let c = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (c.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Relative luminance (WCAG).
pub fn luminance([r, g, b]: [u8; 3]) -> f32 {
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

/// A colour in Oklab: perceived lightness, and two axes whose angle is the
/// hue and whose length the chroma.
#[derive(Clone, Copy, Debug)]
struct Lab {
    l: f32,
    a: f32,
    b: f32,
}

impl Lab {
    fn of([r, g, b]: [u8; 3]) -> Lab {
        let (r, g, b) = (linear(r), linear(g), linear(b));
        let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
        let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
        let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
        Lab {
            l: 0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
            a: 1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
            b: 0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
        }
    }

    /// Linear sRGB, which may lie outside 0..=1.
    fn linear(self) -> [f32; 3] {
        let l = (self.l + 0.396_337_78 * self.a + 0.215_803_76 * self.b).powi(3);
        let m = (self.l - 0.105_561_346 * self.a - 0.063_854_17 * self.b).powi(3);
        let s = (self.l - 0.089_484_18 * self.a - 1.291_485_5 * self.b).powi(3);
        [
            4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
            -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s,
            -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s,
        ]
    }

    /// The nearest sRGB colour of the same lightness and hue: chroma is
    /// reduced until it fits.
    fn rgb(self) -> [u8; 3] {
        let fits = |lab: Lab| lab.linear().iter().all(|c| (-0.0005..=1.0005).contains(c));
        let mut lab = self;
        if !fits(lab) {
            let (mut lo, mut hi) = (0.0f32, 1.0f32);
            for _ in 0..16 {
                let mid = (lo + hi) / 2.0;
                let probe = Lab {
                    a: self.a * mid,
                    b: self.b * mid,
                    ..self
                };
                if fits(probe) { lo = mid } else { hi = mid }
            }
            lab = Lab {
                a: self.a * lo,
                b: self.b * lo,
                ..self
            };
        }
        let [r, g, b] = lab.linear();
        [encoded(r), encoded(g), encoded(b)]
    }

    /// The same colour for a light page: lightness turned around so the page
    /// is light and text dark, the step between neighbours kept roughly.
    fn turned(self) -> Lab {
        Lab {
            l: (LIGHT_PAGE + (self.l - DARK_PAGE) * LIGHT_SLOPE).clamp(0.0, 1.0),
            ..self
        }
    }

    fn chroma(self) -> f32 {
        self.a.hypot(self.b)
    }

    fn distance(self, o: Lab) -> f32 {
        ((self.l - o.l).powi(2) + (self.a - o.a).powi(2) + (self.b - o.b).powi(2)).sqrt()
    }
}

/// [`BG`]'s lightness, and where it lands on a light page.
const DARK_PAGE: f32 = 0.21;
const LIGHT_PAGE: f32 = 0.97;
/// How much darker a role gets for each step it was lighter.
const LIGHT_SLOPE: f32 = -1.05;

/// The nearest entry of the 256-colour cube or grey ramp.
fn ansi256([r, g, b]: [u8; 3]) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let level = |v: u8| {
        (0..6)
            .min_by_key(|&i| (LEVELS[i] as i32 - v as i32).abs())
            .unwrap_or(0)
    };
    let (ri, gi, bi) = (level(r), level(g), level(b));
    let cube = [LEVELS[ri], LEVELS[gi], LEVELS[bi]];
    let avg = (r as u32 + g as u32 + b as u32) / 3;
    let step = (avg.saturating_sub(3) / 10).min(23);
    let grey = (8 + step * 10) as u8;
    let target = Lab::of([r, g, b]);
    if target.distance(Lab::of([grey; 3])) < target.distance(Lab::of(cube)) {
        232 + step as u8
    } else {
        (16 + 36 * ri + 6 * gi + bi) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
        let (x, y) = (luminance(a) + 0.05, luminance(b) + 0.05);
        x.max(y) / x.min(y)
    }

    fn shown(output: Output, colour: Color) -> [u8; 3] {
        match output.colour(colour, false, false) {
            Color::Rgb(r, g, b) => [r, g, b],
            other => panic!("{other:?}"),
        }
    }

    /// Text reads on every surface it sits on, in both themes (WCAG AA for
    /// text, a little less for the dimmest metadata).
    #[test]
    fn roles_keep_their_contrast_in_both_themes() {
        for kind in [Kind::Dark, Kind::Light] {
            let o = Output {
                kind,
                depth: Depth::TrueColor,
                ..Output::default()
            };
            for bg in [BG, PANEL, CARD, CODE] {
                for (name, fg, min) in [
                    ("TEXT", TEXT, 4.5),
                    ("MUTED", MUTED, 4.5),
                    ("DIM", DIM, 3.9),
                    ("ACCENT", ACCENT, 4.5),
                    ("USER", USER, 4.5),
                    ("OK", OK, 4.5),
                    ("ERR", ERR, 4.5),
                    ("WARN", WARN, 4.5),
                    ("CYAN", CYAN, 4.5),
                ] {
                    let c = contrast(shown(o, fg), shown(o, bg));
                    assert!(c >= min, "{kind:?} {name} on {bg:?}: {c:.2}");
                }
            }
            assert!(contrast(shown(o, RULE), shown(o, BG)) >= 2.0, "{kind:?}");
            for (fg, bg) in [(BRIGHT, SELECT), (INK, OK), (INK, ACCENT)] {
                let c = contrast(shown(o, fg), shown(o, bg));
                assert!(c >= 4.5, "{kind:?} {fg:?} on {bg:?}: {c:.2}");
            }
        }
    }

    #[test]
    fn the_light_page_is_light_and_its_text_dark() {
        let o = Output {
            kind: Kind::Light,
            depth: Depth::TrueColor,
            ..Output::default()
        };
        assert!(luminance(shown(o, BG)) > 0.8);
        assert!(luminance(shown(o, TEXT)) < 0.05);
        // Hue survives: the accent stays blue, errors red.
        let [r, _, b] = shown(o, ACCENT);
        assert!(b > r);
        let [r, _, b] = shown(o, ERR);
        assert!(r > b);
        assert_eq!(
            shown(Output::default(), ACCENT),
            rgb(ACCENT),
            "dark 24-bit is what was drawn"
        );
    }

    #[test]
    fn depth_follows_the_environment() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(depth_from(env(&[]), None), Depth::Ansi16);
        assert_eq!(
            depth_from(env(&[("TERM", "xterm-256color")]), None),
            Depth::Ansi256
        );
        assert_eq!(
            depth_from(env(&[("TERM", "xterm-256color"), ("COLORTERM", "truecolor")]), None),
            Depth::TrueColor
        );
        assert_eq!(depth_from(env(&[("TERM", "foot")]), None), Depth::TrueColor);
        assert_eq!(
            depth_from(env(&[("COLORTERM", "truecolor"), ("NO_COLOR", "1")]), None),
            Depth::None
        );
        assert_eq!(
            depth_from(env(&[("NO_COLOR", ""), ("COLORTERM", "24bit")]), None),
            Depth::TrueColor,
            "an empty NO_COLOR is unset"
        );
        assert_eq!(depth_from(env(&[("TERM", "dumb")]), None), Depth::None);
        assert_eq!(
            depth_from(env(&[("NO_COLOR", "1"), ("BRUH_COLORS", "256")]), None),
            Depth::Ansi256
        );
    }

    #[test]
    fn kind_from_override_reply_or_colorfgbg() {
        let none = |_: &str| None;
        assert_eq!(kind_from(none, None, None), Kind::Dark);
        assert_eq!(kind_from(none, None, Some([250, 250, 245])), Kind::Light);
        assert_eq!(kind_from(none, None, Some([30, 30, 40])), Kind::Dark);
        let fgbg = |v: &'static str| move |k: &str| (k == "COLORFGBG").then(|| v.to_string());
        assert_eq!(kind_from(fgbg("0;15"), None, None), Kind::Light);
        assert_eq!(kind_from(fgbg("15;default;0"), None, None), Kind::Dark);
        let forced = |k: &str| (k == "BRUH_THEME").then(|| "light".to_string());
        assert_eq!(kind_from(forced, None, Some([0, 0, 0])), Kind::Light);
    }

    #[test]
    fn configured_choices_yield_only_to_the_environment() {
        let none = |_: &str| None;
        assert_eq!(depth_from(none, Some(Depth::Ansi16)), Depth::Ansi16);
        let no_color = |k: &str| (k == "NO_COLOR").then(|| "1".to_string());
        assert_eq!(
            depth_from(no_color, Some(Depth::TrueColor)),
            Depth::TrueColor,
            "an explicit setting beats NO_COLOR"
        );
        let forced = |k: &str| (k == "BRUH_COLORS").then(|| "none".to_string());
        assert_eq!(depth_from(forced, Some(Depth::TrueColor)), Depth::None);
        assert_eq!(
            kind_from(none, Some(Kind::Light), Some([0, 0, 0])),
            Kind::Light,
            "the setting beats the terminal's reply"
        );
        let dark = |k: &str| (k == "BRUH_THEME").then(|| "dark".to_string());
        assert_eq!(kind_from(dark, Some(Kind::Light), None), Kind::Dark);
    }

    #[test]
    fn configured_colours_are_drawn_as_written_on_a_light_page() {
        static KEPT: [[u8; 3]; 1] = [[0x12, 0x34, 0x56]];
        let o = Output {
            kind: Kind::Light,
            depth: Depth::TrueColor,
            kept: &KEPT,
        };
        let mine = Color::Rgb(0x12, 0x34, 0x56);
        assert_eq!(shown(o, mine), [0x12, 0x34, 0x56]);
        assert_ne!(shown(o, TEXT), rgb(TEXT), "the rest still turns");
        let cube = Output {
            depth: Depth::Ansi256,
            ..o
        };
        assert_eq!(
            cube.colour(mine, false, false),
            Color::Indexed(ansi256([0x12, 0x34, 0x56])),
            "approximated, not turned"
        );
    }

    #[test]
    fn a_configured_colour_equal_to_a_role_turns_with_the_role() {
        // The config examples repeat Tokyo Night's values.
        let configured = vec![rgb(TEXT), rgb(PANEL), rgb(BG), [0x12, 0x34, 0x56]];
        assert_eq!(kept(configured), vec![[0x12, 0x34, 0x56]]);
    }

    #[test]
    fn osc11_and_da1_replies() {
        assert_eq!(
            parse_osc11(b"\x1b]11;rgb:1e1e/2020/2a2a\x07\x1b[?62;22c"),
            Some([0x1e, 0x20, 0x2a])
        );
        assert_eq!(
            parse_osc11(b"\x1b]11;rgb:ff/fa/f0\x1b\\"),
            Some([0xff, 0xfa, 0xf0])
        );
        assert_eq!(parse_osc11(b"\x1b[?62c"), None);
        assert!(has_da1_reply(b"\x1b]11;rgb:0/0/0\x07\x1b[?62;22c"));
        assert!(!has_da1_reply(b"\x1b[?62;22"));
    }

    #[test]
    fn fewer_colours_map_to_what_the_terminal_has() {
        let o = |depth| Output {
            kind: Kind::Dark,
            depth,
            ..Output::default()
        };
        assert_eq!(ansi256([0, 0, 0]), 16);
        assert_eq!(ansi256([255, 255, 255]), 231);
        assert!(matches!(
            o(Depth::Ansi256).colour(ACCENT, false, false),
            Color::Indexed(16..=255)
        ));
        // Named and indexed colours are the terminal's already.
        assert_eq!(
            o(Depth::Ansi256).colour(Color::Green, false, false),
            Color::Green
        );
        let sixteen = o(Depth::Ansi16);
        assert_eq!(sixteen.colour(ERR, false, false), Color::LightRed);
        assert_eq!(sixteen.colour(ACCENT, false, false), Color::LightBlue);
        assert_eq!(sixteen.colour(OK, false, false), Color::LightGreen);
        assert_eq!(sixteen.colour(TEXT, false, false), Color::Reset);
        assert_eq!(
            sixteen.colour(PANEL, true, false),
            Color::Reset,
            "a tint of the page is the page"
        );
        assert_eq!(sixteen.colour(SELECT, true, false), Color::Blue);
        let light = Output {
            kind: Kind::Light,
            depth: Depth::Ansi16,
            ..Output::default()
        };
        assert_eq!(light.colour(ERR, false, false), Color::Red);
        assert_eq!(light.colour(SELECT, true, false), Color::LightBlue);
    }

    #[test]
    fn without_colour_a_selection_is_reverse_video() {
        let o = Output {
            kind: Kind::Dark,
            depth: Depth::None,
            ..Output::default()
        };
        let mut buf = Buffer::empty(ratatui::layout::Rect::new(0, 0, 3, 1));
        buf[(0, 0)].set_fg(TEXT).set_bg(SELECT);
        buf[(1, 0)].set_fg(ACCENT).set_bg(PANEL);
        buf[(2, 0)].set_fg(Color::Green);
        o.apply(&mut buf);
        assert!(buf.content.iter().all(|c| c.fg == Color::Reset && c.bg == Color::Reset));
        assert!(buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(1, 0)].modifier.contains(Modifier::REVERSED));
        let styled = o.style(Style::default().fg(OK).bg(SELECT));
        assert_eq!(styled.fg, Some(Color::Reset));
        assert!(styled.add_modifier.contains(Modifier::REVERSED));
    }
}
