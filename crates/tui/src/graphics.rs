//! Pictures in the terminal: which protocol it speaks, and the bytes that
//! draw an RGB image with it. No I/O beyond the one capability query.
//!
//! Kitty's graphics protocol (kitty, Ghostty, WezTerm) is preferred: lossless
//! RGB, placed at a pixel offset inside a cell, replaced in place by id.
//! Sixel (foot, WezTerm, xterm, mlterm, Windows Terminal, tmux 3.4) is next:
//! a 256-colour palette, placed at a cell. Anything else gets half blocks
//! (▀ with a foreground and background colour), two pixels per cell.

use std::fmt::Write as _;
use std::io::Write as _;

use image::RgbImage;

/// How pictures reach this terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Kitty,
    Sixel,
    Blocks,
}

/// What the terminal said it can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub protocol: Protocol,
    /// Mouse reports in pixels (SGR-Pixels, mode 1016), not cells.
    pub pixel_mouse: bool,
    /// One cell, in pixels, as the terminal reported it (CSI 16 t).
    pub cell: Option<(u32, u32)>,
}

/// The environment variable that overrides detection: `kitty`, `sixel` or
/// `blocks`. For a terminal that answers wrongly, or not at all (a
/// multiplexer in between).
pub const OVERRIDE: &str = "BRUH_TERMINAL_GRAPHICS";

/// The queries, in the order they are answered: kitty's graphics query
/// (only a kitty-protocol terminal replies), SGR-Pixels mode (DECRQM), the
/// cell size, and primary device attributes last, which every terminal
/// answers — its reply ends the wait.
pub const QUERY: &[u8] = b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[?1016$p\x1b[16t\x1b[c";

/// Whether `replies` holds the primary device attributes, the last reply.
pub fn answered(replies: &[u8]) -> bool {
    da1(&String::from_utf8_lossy(replies)).is_some()
}

/// The parameters of a primary device attributes reply, `CSI ? … c`.
fn da1(replies: &str) -> Option<Vec<String>> {
    let start = replies.find("\x1b[?")?;
    let rest = &replies[start + 3..];
    let end = rest.find(|c: char| !(c.is_ascii_digit() || c == ';'))?;
    (rest.as_bytes()[end] == b'c')
        .then(|| rest[..end].split(';').map(String::from).collect())
        .or_else(|| da1(&rest[end..]))
}

/// Read the terminal's replies to [`QUERY`] (and `override_`, the value of
/// [`OVERRIDE`]) into what it can do. `cell_fallback` is the cell size the
/// window size implies, when the terminal does not answer CSI 16 t.
pub fn parse(replies: &[u8], override_: Option<&str>, cell_fallback: Option<(u32, u32)>) -> Caps {
    let text = String::from_utf8_lossy(replies);
    let kitty = text.contains("\x1b_Gi=31;OK");
    let sixel = da1(&text).is_some_and(|params| params.iter().skip(1).any(|p| p == "4"));
    // 1 set, 2 reset, 3 permanently set: known. 0 and 4 are not usable.
    let pixel_mouse = ["\x1b[?1016;1$y", "\x1b[?1016;2$y", "\x1b[?1016;3$y"]
        .iter()
        .any(|reply| text.contains(reply));
    let cell = cell_size(&text).or(cell_fallback);
    let mut protocol = if kitty {
        Protocol::Kitty
    } else if sixel {
        Protocol::Sixel
    } else {
        Protocol::Blocks
    };
    match override_
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("kitty") => protocol = Protocol::Kitty,
        Some("sixel") => protocol = Protocol::Sixel,
        Some("blocks" | "none" | "off") => protocol = Protocol::Blocks,
        _ => {}
    }
    // Pixel protocols place pixels: without a cell size, nothing lines up.
    if cell.is_none() {
        protocol = Protocol::Blocks;
    }
    Caps {
        protocol,
        pixel_mouse: pixel_mouse && cell.is_some(),
        cell,
    }
}

/// `CSI 6 ; height ; width t`.
fn cell_size(text: &str) -> Option<(u32, u32)> {
    let start = text.find("\x1b[6;")?;
    let rest = &text[start + 4..];
    let end = rest.find('t')?;
    let (h, w) = rest[..end].split_once(';')?;
    let (w, h) = (w.parse().ok()?, h.parse().ok()?);
    (w > 0 && h > 0 && w < 1000 && h < 1000).then_some((w, h))
}

/// Ask the terminal, waiting at most `wait`. The caller must own the input:
/// nothing else may be reading the terminal.
#[cfg(unix)]
pub fn query(wait: std::time::Duration) -> Vec<u8> {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;
    let Ok(mut tty) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    else {
        return Vec::new();
    };
    let _ = std::io::stdout().flush();
    if tty.write_all(QUERY).and_then(|()| tty.flush()).is_err() {
        return Vec::new();
    }
    let started = std::time::Instant::now();
    let mut replies = Vec::new();
    let mut buf = [0u8; 1024];
    let readable = |tty: &std::fs::File, ms: i32| {
        let mut fd = libc::pollfd {
            fd: tty.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: one valid pollfd for the duration of the call.
            let ready = unsafe { libc::poll(&mut fd, 1, ms) };
            if ready < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            return ready > 0;
        }
    };
    while !answered(&replies) {
        // A terminal that has begun to answer is waited for longer (a slow
        // link): a reply arriving after we stop reading would reach the key
        // parser, which buffers an unknown `CSI ?` reply and swallows keys.
        let wait = if replies.is_empty() { wait } else { wait * 4 };
        let left = (started + wait).saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let ms = i32::try_from(left.as_millis().max(1)).unwrap_or(i32::MAX);
        if !readable(&tty, ms) {
            break;
        }
        match tty.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => replies.extend_from_slice(&buf[..n]),
        }
    }
    // Whatever trails the answer (or a late one) is not input either.
    while readable(&tty, 20) {
        match tty.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => replies.extend_from_slice(&buf[..n]),
        }
    }
    replies
}

#[cfg(not(unix))]
pub fn query(_wait: std::time::Duration) -> Vec<u8> {
    Vec::new()
}

// ------------------------------------------------------------------ placing

/// Where a picture goes: its top-left cell, the pixel offset inside that
/// cell (kitty only), and its size in pixels. `origin` is its top-left
/// pixel on the screen, for mapping a pointer back onto it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub col: u16,
    pub row: u16,
    pub x_offset: u32,
    pub y_offset: u32,
    pub width: u32,
    pub height: u32,
    pub origin: (u32, u32),
}

/// Fit a `source`-sized picture, aspect kept, centred in the cells
/// `(x, y, cols, rows)` whose cells are `cell` pixels. A sixel starts at a
/// cell and is a whole number of six-pixel bands high; half blocks have
/// cells of (1, 2) and are an even number of pixels high.
pub fn place(
    area: (u16, u16, u16, u16),
    cell: (u32, u32),
    source: (u32, u32),
    protocol: Protocol,
) -> Option<Placement> {
    let (x, y, cols, rows) = area;
    let (cw, ch) = cell;
    let (sw, sh) = source;
    if cols == 0 || rows == 0 || cw == 0 || ch == 0 || sw == 0 || sh == 0 {
        return None;
    }
    let (aw, ah) = (u32::from(cols) * cw, u32::from(rows) * ch);
    let scale = (f64::from(aw) / f64::from(sw)).min(f64::from(ah) / f64::from(sh));
    let mut width = ((f64::from(sw) * scale).round() as u32).clamp(1, aw);
    let mut height = ((f64::from(sh) * scale).round() as u32).clamp(1, ah);
    match protocol {
        Protocol::Sixel => height -= height % 6,
        Protocol::Blocks => height -= height % 2,
        Protocol::Kitty => {}
    }
    if height == 0 {
        return None;
    }
    let (left, top) = ((aw - width) / 2, (ah - height) / 2);
    let (dx, dy) = (left / cw, top / ch);
    let (x_offset, y_offset) = match protocol {
        Protocol::Kitty => (left % cw, top % ch),
        Protocol::Sixel | Protocol::Blocks => (0, 0),
    };
    if protocol == Protocol::Sixel {
        // From a cell edge, the picture must still fit.
        width = width.min(aw - dx * cw);
    }
    let col = x + dx as u16;
    let row = y + dy as u16;
    Some(Placement {
        col,
        row,
        x_offset,
        y_offset,
        width,
        height,
        origin: (
            u32::from(col) * cw + x_offset,
            u32::from(row) * ch + y_offset,
        ),
    })
}

// ----------------------------------------------------------------- encoding

/// The kitty image id this frontend draws with.
pub const KITTY_ID: u32 = 0x6272;

/// Delete every placement of our image.
pub fn kitty_delete() -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={KITTY_ID},q=2\x1b\\").into_bytes()
}

/// Transmit and place `image` at `at`, replacing the last one. Quiet (`q=2`):
/// a reply would arrive as input.
pub fn kitty(image: &RgbImage, at: &Placement) -> Vec<u8> {
    use base64::Engine as _;
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let _ = z.write_all(image.as_raw());
    let packed = z.finish().unwrap_or_default();
    let data = base64::engine::general_purpose::STANDARD.encode(packed);
    let mut out = Vec::with_capacity(data.len() + data.len() / 4096 * 16 + 128);
    out.extend_from_slice(cursor_to(at.col, at.row).as_bytes());
    let chunks: Vec<&[u8]> = data.as_bytes().chunks(4096).collect();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            let _ = write!(
                out,
                "\x1b_Ga=T,f=24,o=z,s={},v={},i={KITTY_ID},p=1,q=2,C=1,X={},Y={},m={more};",
                image.width(),
                image.height(),
                at.x_offset,
                at.y_offset,
            );
        } else {
            let _ = write!(out, "\x1b_Gm={more},q=2;");
        }
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

fn cursor_to(col: u16, row: u16) -> String {
    format!("\x1b[{};{}H", u32::from(row) + 1, u32::from(col) + 1)
}

/// 216 colours of a 6×6×6 cube, then 40 greys: the greys carry text and
/// page chrome cleanly; the cube, dithered, carries pictures.
const CUBE: [u8; 6] = [0, 51, 102, 153, 204, 255];
const GREYS: usize = 40;

fn grey_level(i: usize) -> u8 {
    ((i * 255 + (GREYS - 1) / 2) / (GREYS - 1)) as u8
}

const BAYER: [[i16; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

/// The palette index for one pixel at `(x, y)`.
fn quantize(r: u8, g: u8, b: u8, x: u32, y: u32) -> u8 {
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    if max - min < 10 {
        let luma = (u32::from(r) + u32::from(g) + u32::from(b)) / 3;
        let i = (luma * (GREYS as u32 - 1) + 127) / 255;
        return 216 + i as u8;
    }
    // Ordered dither within a cube step (51), so flat areas stay flat.
    let t = (BAYER[(y & 3) as usize][(x & 3) as usize] * 2 - 15) * 51 / 32;
    let level = |v: u8| -> usize { ((i16::from(v) + t).clamp(0, 255) as usize * 5 + 127) / 255 };
    (level(r) * 36 + level(g) * 6 + level(b)) as u8
}

/// `image` as a sixel at `at`'s cell.
pub fn sixel(image: &RgbImage, at: &Placement) -> Vec<u8> {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let raw = image.as_raw();
    let mut index = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let p = (y * w + x) * 3;
            index[y * w + x] = quantize(raw[p], raw[p + 1], raw[p + 2], x as u32, y as u32);
        }
    }
    let mut out = String::with_capacity(w * h / 2);
    out.push_str(&cursor_to(at.col, at.row));
    // P2=1: pixels left unset keep what is under them (none are).
    let _ = write!(out, "\x1bP0;1;0q\"1;1;{w};{h}");
    let percent = |v: u8| (u32::from(v) * 100 + 127) / 255;
    for (i, &r) in CUBE.iter().enumerate() {
        for (j, &g) in CUBE.iter().enumerate() {
            for (k, &b) in CUBE.iter().enumerate() {
                let n = i * 36 + j * 6 + k;
                let _ = write!(out, "#{n};2;{};{};{}", percent(r), percent(g), percent(b));
            }
        }
    }
    for i in 0..GREYS {
        let v = percent(grey_level(i));
        let _ = write!(out, "#{};2;{v};{v};{v}", 216 + i);
    }
    // Per band: for every colour present, the columns it occupies and which
    // of the six rows. Built in one pass over the band.
    let mut runs: Vec<Vec<(u16, u8)>> = vec![Vec::new(); 256];
    let mut used: Vec<u8> = Vec::with_capacity(256);
    for top in (0..h).step_by(6) {
        let rows = (h - top).min(6);
        for x in 0..w {
            for dy in 0..rows {
                let c = index[(top + dy) * w + x];
                let list = &mut runs[usize::from(c)];
                match list.last_mut() {
                    Some((at, mask)) if usize::from(*at) == x => *mask |= 1 << dy,
                    _ => {
                        if list.is_empty() {
                            used.push(c);
                        }
                        list.push((x as u16, 1 << dy));
                    }
                }
            }
        }
        for (n, &c) in used.iter().enumerate() {
            if n > 0 {
                out.push('$');
            }
            let _ = write!(out, "#{c}");
            let mut run = Run::default();
            let mut next = 0u16;
            for &(x, mask) in &runs[usize::from(c)] {
                run.push(&mut out, b'?', usize::from(x - next));
                run.push(&mut out, 63 + mask, 1);
                next = x + 1;
            }
            run.flush(&mut out);
            runs[usize::from(c)].clear();
        }
        used.clear();
        // A graphics new line between bands, none after the last.
        if top + 6 < h {
            out.push('-');
        }
    }
    out.push_str("\x1b\\");
    out.into_bytes()
}

/// Run-length encoding of sixel characters: `!n` before a repeated one.
#[derive(Default)]
struct Run {
    ch: u8,
    count: usize,
}

impl Run {
    fn push(&mut self, out: &mut String, ch: u8, count: usize) {
        if count == 0 {
            return;
        }
        if self.count > 0 && self.ch != ch {
            self.flush(out);
        }
        self.ch = ch;
        self.count += count;
    }

    fn flush(&mut self, out: &mut String) {
        let ch = char::from(self.ch);
        match self.count {
            0 => {}
            1..=3 => out.extend(std::iter::repeat_n(ch, self.count)),
            n => {
                let _ = write!(out, "!{n}{ch}");
            }
        }
        self.count = 0;
    }
}

/// Decode a JPEG and scale it to `width` × `height`.
pub fn decode_scaled(jpeg: &[u8], width: u32, height: u32) -> anyhow::Result<RgbImage> {
    let image = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)?.to_rgb8();
    if image.dimensions() == (width, height) {
        return Ok(image);
    }
    // Triangle is bilinear up and an area filter down: text stays legible
    // both ways, for a fraction of Lanczos' cost.
    Ok(image::imageops::resize(
        &image,
        width,
        height,
        image::imageops::FilterType::Triangle,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_choose_the_best_protocol_and_pixel_mouse() {
        let foot = b"\x1b[?1016;2$y\x1b[6;20;10t\x1b[?62;4;22c";
        assert!(answered(foot));
        assert_eq!(
            parse(foot, None, None),
            Caps {
                protocol: Protocol::Sixel,
                pixel_mouse: true,
                cell: Some((10, 20)),
            }
        );
        let kitty = b"\x1b_Gi=31;OK\x1b\\\x1b[?1016;2$y\x1b[6;18;9t\x1b[?62;c";
        assert_eq!(parse(kitty, None, None).protocol, Protocol::Kitty);
        let plain = b"\x1b[?1016;0$y\x1b[?1;2c";
        let caps = parse(plain, None, Some((8, 16)));
        assert_eq!(caps.protocol, Protocol::Blocks);
        assert!(!caps.pixel_mouse);
        assert!(!answered(b"\x1b[?1016;2$y"));
    }

    #[test]
    fn without_a_cell_size_pixels_cannot_be_placed() {
        let caps = parse(b"\x1b[?62;4c", Some("sixel"), None);
        assert_eq!(caps.protocol, Protocol::Blocks);
        assert_eq!(
            parse(b"\x1b[?62;4c", Some("kitty"), Some((8, 16))).protocol,
            Protocol::Kitty
        );
        assert_eq!(
            parse(
                b"\x1b_Gi=31;OK\x1b\\\x1b[?62c",
                Some("blocks"),
                Some((8, 16))
            )
            .protocol,
            Protocol::Blocks
        );
    }

    #[test]
    fn placement_fits_centres_and_respects_each_protocol() {
        // 100x40 cells of 10x20 px: a 1000x800 px area; a 1280x800 page.
        let kitty = place((0, 1, 100, 40), (10, 20), (1280, 800), Protocol::Kitty).unwrap();
        assert_eq!((kitty.width, kitty.height), (1000, 625));
        assert_eq!(kitty.origin.1, 20 + (800 - 625) / 2);
        assert!(kitty.y_offset < 20);
        let sixel = place((0, 1, 100, 40), (10, 20), (1280, 800), Protocol::Sixel).unwrap();
        assert_eq!(sixel.height % 6, 0);
        assert_eq!(sixel.x_offset, 0);
        assert_eq!(sixel.origin.1 % 20, 0);
        let blocks = place((0, 1, 100, 40), (1, 2), (1280, 800), Protocol::Blocks).unwrap();
        assert_eq!(blocks.width, 100);
        assert_eq!(blocks.height % 2, 0);
        assert!(place((0, 0, 0, 5), (10, 20), (1, 1), Protocol::Kitty).is_none());
    }

    #[test]
    fn sixel_encodes_bands_runs_and_greys() {
        let mut image = RgbImage::new(12, 7);
        for (x, _, p) in image.enumerate_pixels_mut() {
            *p = if x < 6 {
                image::Rgb([255, 255, 255])
            } else {
                image::Rgb([0, 0, 0])
            };
        }
        let at = Placement {
            col: 2,
            row: 3,
            x_offset: 0,
            y_offset: 0,
            width: 12,
            height: 7,
            origin: (20, 60),
        };
        let out = String::from_utf8(sixel(&image, &at)).unwrap();
        assert!(out.starts_with("\x1b[4;3H\x1bP0;1;0q\"1;1;12;7"));
        assert!(out.ends_with("\x1b\\"));
        assert_eq!(out.matches('-').count(), 1, "one band boundary for 7 rows");
        // White is the last grey, black the first; six full columns each.
        assert!(out.contains(&format!("#{}!6~", 216 + GREYS - 1)), "{out}");
        assert!(out.contains("#216!6?!6~"), "{out}");
    }

    #[test]
    fn kitty_transmits_in_chunks_and_places_quietly() {
        let image = RgbImage::from_fn(300, 300, |x, y| {
            image::Rgb([(x ^ y) as u8, x as u8, y as u8])
        });
        let at = place((0, 0, 40, 20), (10, 20), (300, 300), Protocol::Kitty).unwrap();
        let out = String::from_utf8(kitty(&image, &at)).unwrap();
        assert!(out.contains(&format!(
            "a=T,f=24,o=z,s=300,v=300,i={KITTY_ID},p=1,q=2,C=1"
        )));
        assert!(out.contains("\x1b_Gm=0,q=2;"));
        assert!(out.matches("\x1b_G").count() > 1);
    }
}
