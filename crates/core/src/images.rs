//! Images from tools: admitted once into history, fitted per request.
//!
//! **Admitted** as a tool returns them ([`admit`]): every image is decoded,
//! because one a provider cannot read is refused on that request and, since
//! history is resent, on every request after. An image that does not decode,
//! or is not a PNG, JPEG, GIF or WebP, is not admitted and the result says why;
//! GIF and WebP become PNG, losslessly, because PNG and JPEG are what every
//! provider takes. Nothing is resized here. History keeps what the tool drew.
//!
//! **Fitted** as each request is built ([`view`]), to the receiving provider's
//! `image_edge` and `image_bytes`. Every image in history is resent every step,
//! so its size is paid on every request, and what is worth sending depends on
//! the provider: one scales any longer edge down anyway and caps a request at
//! 32 MiB, another takes hundreds of megabytes. Switching provider
//! re-fits from the original. A copy is made once per image and limit and
//! reused, so every step sends identical bytes and the prompt cache holds.
//!
//! Generic on purpose: `read`, `browser`, `desktop` and MCP
//! tools all return images, and none of them should have to remember this.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock, Mutex};

use base64::Engine;
use image::{DynamicImage, GenericImageView, imageops::FilterType};

use crate::item::{Image, Item};
use crate::provider::{IMAGE_EDGE_FLOOR, RequestLimits};
use crate::tool::Done;

/// The largest image decoded. The bound is on the work of decoding.
const DECODE_MAX: usize = 20_000_000;

/// Admit every image in `done`, noting each change in its text.
pub(crate) async fn admit(mut done: Done) -> Done {
    if done.images.is_empty() {
        return done;
    }
    let images = std::mem::take(&mut done.images);
    let count = images.len();
    // Decoding and encoding a large image is real CPU time; it does not
    // belong on a runtime thread.
    let admitted =
        tokio::task::spawn_blocking(move || images.into_iter().map(admit_one).collect::<Vec<_>>())
            .await;
    let admitted = match admitted {
        Ok(admitted) => admitted,
        Err(e) => {
            push_result_note(
                &mut done,
                format!("[images not sent: checking them failed: {e}]"),
            );
            return done;
        }
    };
    for (n, (image, note)) in admitted.into_iter().enumerate() {
        if let Some(image) = image {
            done.images.push(image);
        }
        if let Some(note) = note {
            push_result_note(&mut done, format!("[image{}: {note}]", which(n, count)));
        }
    }
    done
}

fn which(n: usize, count: usize) -> String {
    if count == 1 {
        String::new()
    } else {
        format!(" {} of {count}", n + 1)
    }
}

fn push_result_note(done: &mut Done, note: String) {
    if done.output_kind.is_text() {
        push_note(&mut done.text, note);
    } else {
        done.metadata.notes.push(note);
    }
}

fn push_note(text: &mut String, note: String) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&note);
}

fn decode_base64(image: &Image) -> Result<Vec<u8>, String> {
    if image.data.len() / 4 * 3 > DECODE_MAX {
        return Err(format!(
            "{} bytes is more than the {DECODE_MAX} that are decoded",
            image.data.len() / 4 * 3
        ));
    }
    base64::engine::general_purpose::STANDARD
        .decode(&image.data)
        .map_err(|e| format!("its base64 is malformed: {e}"))
}

/// The image to admit, if any, and what to tell the model about it.
fn admit_one(image: Image) -> (Option<Image>, Option<String>) {
    let bytes = match decode_base64(&image) {
        Ok(bytes) => bytes,
        Err(e) => return (None, Some(format!("not sent: {e}"))),
    };
    let Some((format, media_type)) = sniff(&bytes) else {
        return (
            None,
            Some(
                "not sent: it is not a PNG, JPEG, GIF or WebP, and a provider refuses an \
                 image it cannot read — and every request after, since history is resent"
                    .into(),
            ),
        );
    };
    let decoded = match image::load_from_memory_with_format(&bytes, format) {
        Ok(decoded) => decoded,
        Err(e) => {
            return (
                None,
                Some(format!(
                    "not sent: it could not be decoded ({e}), and a provider refuses an image \
                     it cannot read — and every request after, since history is resent"
                )),
            );
        }
    };
    if passes(media_type) {
        // Under the type its bytes declare, not the one the tool claimed.
        return (
            Some(Image {
                media_type: media_type.into(),
                data: image.data,
            }),
            None,
        );
    }
    match encode_png(&decoded) {
        Ok(png) => {
            let (w, h) = decoded.dimensions();
            let note = format!(
                "{w}x{h} {media_type} of {} bytes, converted to image/png of {} bytes, a format \
                 every provider takes",
                bytes.len(),
                png.len()
            );
            (
                Some(Image {
                    media_type: "image/png".into(),
                    data: base64::engine::general_purpose::STANDARD.encode(&png),
                }),
                Some(note),
            )
        }
        Err(e) => (
            None,
            Some(format!("not sent: could not convert it to PNG: {e}")),
        ),
    }
}

/// The formats every provider takes as they are. GIF and WebP are not taken
/// by every provider, so they are converted.
fn passes(media_type: &str) -> bool {
    matches!(media_type, "image/png" | "image/jpeg")
}

/// What the bytes are, whatever the tool called them.
fn sniff(bytes: &[u8]) -> Option<(image::ImageFormat, &'static str)> {
    use image::ImageFormat::*;
    match image::guess_format(bytes).ok()? {
        Png => Some((Png, "image/png")),
        Jpeg => Some((Jpeg, "image/jpeg")),
        Gif => Some((Gif, "image/gif")),
        WebP => Some((WebP, "image/webp")),
        _ => None,
    }
}

/// A copy of an image made to fit one provider's limits, and the sentence
/// that tells the model so.
struct Fitted {
    image: Image,
    note: String,
}

/// Which image, at which limits. The image is named by its content, so a
/// switch back to an earlier provider finds its copies again.
type Key = (u64, usize, Option<u32>, Option<u64>);

/// `None` records an image that fits as it is, so it is not decoded again.
static FITTED: LazyLock<Mutex<HashMap<Key, Option<Arc<Fitted>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Copies are at most `image_bytes` each; this bounds how many are kept.
const FITTED_MAX: usize = 2048;

fn key(image: &Image, edge: Option<u32>, bytes: Option<u64>) -> Key {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    image.data.hash(&mut hasher);
    (hasher.finish(), image.data.len(), edge, bytes)
}

/// `items` as the provider with `limits` should receive them: every image over
/// its `image_edge` or `image_bytes` replaced by a copy that fits, and the
/// result's text saying so. History is not changed.
pub(crate) async fn view(items: Vec<Item>, limits: RequestLimits) -> Vec<Item> {
    fitted_view(items.into(), limits).await.into_owned()
}

pub(crate) async fn fitted_view(
    mut items: std::borrow::Cow<'_, [Item]>,
    limits: RequestLimits,
) -> std::borrow::Cow<'_, [Item]> {
    let edge = limits.image_edge.map(|edge| edge.max(IMAGE_EDGE_FLOOR));
    let max_bytes = limits.image_bytes;
    if (edge.is_none() && max_bytes.is_none())
        || !items
            .iter()
            .any(|item| matches!(item, Item::ToolResult { images, .. } if !images.is_empty()))
    {
        return items;
    }
    let keys: Vec<Vec<Key>> = items
        .iter()
        .map(|item| match item {
            Item::ToolResult { images, .. } => images
                .iter()
                .map(|image| key(image, edge, max_bytes))
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    let misses: Vec<(Key, Image)> = {
        let fitted = FITTED.lock().unwrap();
        let mut misses = Vec::new();
        for (item, keys) in items.iter().zip(&keys) {
            if let Item::ToolResult { images, .. } = item {
                for (image, key) in images.iter().zip(keys) {
                    if !fitted.contains_key(key) && !misses.iter().any(|(k, _)| k == key) {
                        misses.push((*key, image.clone()));
                    }
                }
            }
        }
        misses
    };
    if !misses.is_empty() {
        let made = tokio::task::spawn_blocking(move || {
            misses
                .into_iter()
                .map(|(key, image)| (key, fit_image(&image, edge, max_bytes).map(Arc::new)))
                .collect::<Vec<_>>()
        })
        .await;
        if let Ok(made) = made {
            let mut fitted = FITTED.lock().unwrap();
            if fitted.len() + made.len() > FITTED_MAX {
                fitted.clear();
            }
            fitted.extend(made);
        }
    }
    let replacements = {
        let fitted = FITTED.lock().unwrap();
        let mut replacements = Vec::new();
        for (at, keys) in keys.iter().enumerate() {
            for (n, key) in keys.iter().enumerate() {
                if let Some(Some(copy)) = fitted.get(key) {
                    replacements.push((at, n, Arc::clone(copy)));
                }
            }
        }
        replacements
    };
    if !replacements.is_empty() {
        let items = items.to_mut();
        for (at, n, copy) in replacements {
            if let Item::ToolResult { images, output, .. } = &mut items[at] {
                images[n] = copy.image.clone();
                push_note(
                    output.make_mut(),
                    format!("[image{}: {}]", which(n, images.len()), copy.note),
                );
            }
        }
    }
    items
}

/// A copy of `image` within `edge` pixels on a side and `max_bytes`, or `None`
/// when it already fits — or cannot be decoded, in which case it goes as it is
/// and the provider decides, as before it was admitted.
///
/// A scaled PNG stays lossless PNG when that fits, because screenshots and
/// diagrams are what PNGs usually are and JPEG smears their text. Otherwise
/// JPEG at falling quality, then smaller again; that always ends, since once
/// down to 1x1 we stop and fall back to the highest-resolution copy within
/// `max_bytes`, if any. The copy tries never to cost more than the original:
/// re-encoding a heavily compressed JPEG at a higher quality adds bytes while
/// losing pixels — seen in the lab, 288 KB at 3200 pixels became 368 KB at 2000.
/// A tiny original already smaller than a minimal JPEG header (e.g. a wide
/// grayscale strip) cannot shrink further in bytes, so the edge-scaled copy
/// within `max_bytes` is sent instead of spinning at 1x1.
fn fit_image(image: &Image, edge: Option<u32>, max_bytes: Option<u64>) -> Option<Fitted> {
    let bytes = decode_base64(image).ok()?;
    let (format, from_type) = sniff(&bytes)?;
    let mut decoded = image::load_from_memory_with_format(&bytes, format).ok()?;
    let from = decoded.dimensions();
    let edge = edge.unwrap_or(u32::MAX);
    let max_bytes = max_bytes.map_or(usize::MAX, |b| b as usize);
    if from.0.max(from.1) <= edge && bytes.len() <= max_bytes {
        return None;
    }
    if from.0.max(from.1) > edge {
        decoded = decoded.resize(edge, edge, FilterType::CatmullRom);
    }
    let budget = max_bytes.min(bytes.len());
    let lossless = from_type == "image/png";
    let mut fallback: Option<((u32, u32), &'static str, Vec<u8>)> = None;
    let (to, media_type, fitted) = loop {
        let to = decoded.dimensions();
        let mut chosen = None;
        let mut iter_best: Option<(&'static str, Vec<u8>)> = None;
        // Re-encoding a PNG at its own size gains nothing; PNG once scaled.
        let candidates =
            (lossless && to != from)
                .then(|| encode_png(&decoded).map(|png| ("image/png", png)))
                .into_iter()
                .chain([85, 70, 55, 40].into_iter().map(|quality| {
                    encode_jpeg(&decoded, quality).map(|jpeg| ("image/jpeg", jpeg))
                }));
        for encoded in candidates {
            let Ok((media_type, buf)) = encoded else {
                return None;
            };
            if buf.len() <= budget {
                chosen = Some((media_type, buf));
                break;
            }
            if fallback.is_none()
                && buf.len() <= max_bytes
                && iter_best.as_ref().is_none_or(|(_, b)| buf.len() < b.len())
            {
                iter_best = Some((media_type, buf));
            }
        }
        if let Some((media_type, buf)) = chosen {
            break (to, media_type, buf);
        }
        if fallback.is_none()
            && let Some((media_type, buf)) = iter_best
        {
            fallback = Some((to, media_type, buf));
        }
        let next = (
            ((u64::from(to.0) * 3 / 4) as u32).max(1),
            ((u64::from(to.1) * 3 / 4) as u32).max(1),
        );
        if next == to {
            break fallback?;
        }
        decoded = decoded.resize(next.0, next.1, FilterType::CatmullRom);
        if decoded.dimensions() == to {
            break fallback?;
        }
    };

    let limit = match (edge, max_bytes) {
        (u32::MAX, b) => format!("{} KB", b / 1024),
        (e, usize::MAX) => format!("{e} pixels"),
        (e, b) => format!("{e} pixels and {} KB", b / 1024),
    };
    let note = if from == to {
        format!(
            "{}x{} {from_type} of {} bytes, sent to this model re-encoded as \
             {media_type} of {} bytes to fit its {limit}",
            from.0,
            from.1,
            bytes.len(),
            fitted.len()
        )
    } else {
        format!(
            "{}x{} {from_type} of {} bytes, sent to this model as {}x{} {media_type} \
             of {} bytes to fit its {limit}; the original has more detail",
            from.0,
            from.1,
            bytes.len(),
            to.0,
            to.1,
            fitted.len()
        )
    };
    Some(Fitted {
        image: Image {
            media_type: media_type.into(),
            data: base64::engine::general_purpose::STANDARD.encode(&fitted),
        },
        note,
    })
}

fn encode_png(image: &DynamicImage) -> image::ImageResult<Vec<u8>> {
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

/// JPEG has no transparency; a transparent pixel becomes white rather than
/// whatever color happened to be stored under an alpha of zero.
fn encode_jpeg(image: &DynamicImage, quality: u8) -> image::ImageResult<Vec<u8>> {
    use image::ImageEncoder;
    let rgb = if image.color().has_alpha() {
        let mut rgba = image.to_rgba8();
        for pixel in rgba.pixels_mut() {
            let [r, g, b, a] = pixel.0;
            let over =
                |c: u8| ((u16::from(c) * u16::from(a) + 255 * (255 - u16::from(a))) / 255) as u8;
            pixel.0 = [over(r), over(g), over(b), 255];
        }
        DynamicImage::ImageRgba8(rgba).to_rgb8()
    } else {
        image.to_rgb8()
    };
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).write_image(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Something like a frame contact sheet: smooth regions, hard edges and
    /// grain, so it compresses the way a photo does rather than to nothing.
    fn sheet(width: u32, height: u32, alpha: bool) -> DynamicImage {
        let mut seed = 0x2545_f491_u32;
        let rgba = image::RgbaImage::from_fn(width, height, |x, y| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let grain = (seed % 48) as u8;
            let cell = ((x / 160 + y / 90) % 2) as u8 * 90;
            let a = if alpha && x < width / 4 { 0 } else { 255 };
            image::Rgba([
                (x * 255 / width) as u8 / 2 + cell / 2 + grain,
                (y * 255 / height) as u8 / 2 + grain,
                cell + grain,
                a,
            ])
        });
        DynamicImage::ImageRgba8(rgba)
    }

    fn jpeg(image: &DynamicImage, quality: u8) -> Vec<u8> {
        encode_jpeg(image, quality).unwrap()
    }

    fn png(image: &DynamicImage) -> Vec<u8> {
        encode_png(image).unwrap()
    }

    fn encoded(media_type: &str, bytes: &[u8]) -> Image {
        Image {
            media_type: media_type.into(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    fn done(images: &[(&str, Vec<u8>)]) -> Done {
        Done::ok("result").with_images(images.iter().map(|(t, b)| encoded(t, b)).collect())
    }

    fn result(images: &[(&str, Vec<u8>)]) -> Vec<Item> {
        vec![Item::ToolResult {
            id: "c1".into(),
            output: "result".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: images.iter().map(|(t, b)| encoded(t, b)).collect(),
        }]
    }

    fn sent(items: &[Item]) -> (&str, &[Image]) {
        match &items[0] {
            Item::ToolResult { output, images, .. } => (output, images),
            other => panic!("{other:?}"),
        }
    }

    fn decoded(image: &Image) -> (DynamicImage, usize) {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .unwrap();
        (image::load_from_memory(&bytes).unwrap(), bytes.len())
    }

    const KB500: u64 = 500 * 1024;

    fn limits(edge: Option<u32>, bytes: Option<u64>) -> RequestLimits {
        RequestLimits {
            image_edge: edge,
            image_bytes: bytes,
            ..Default::default()
        }
    }

    // ── admit ───────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn image_diagnostics_never_modify_declared_json_or_raw_text() {
        let body = "raw\r\n";
        let raw = Done::raw_text(
            body,
            crate::tool::ReadMetadata {
                path: "/raw.txt".into(),
                file_bytes: body.len(),
                total_lines: 1,
                start_line: 1,
                start_byte: 0,
                end_byte: body.len(),
                selected_end_byte: body.len(),
                truncated: false,
            },
        );
        for original in [Done::json(serde_json::json!({"status":"ok"})), raw] {
            let before = original.code_value(true).unwrap();
            let checked = admit(
                original
                    .clone()
                    .with_images(vec![encoded("image/png", b"invalid")]),
            )
            .await;
            assert_eq!(checked.text, original.text);
            assert_eq!(checked.output_kind, original.output_kind);
            assert_eq!(checked.code_value(true).unwrap(), before);
            assert!(checked.images.is_empty());
            assert_eq!(checked.metadata.notes.len(), 1);
            assert!(checked.metadata.notes[0].contains("not sent"));
        }
    }

    /// History keeps what the tool drew: fitting is per request, per provider.
    #[tokio::test]
    async fn a_large_image_is_admitted_unchanged() {
        let before = done(&[("image/jpeg", jpeg(&sheet(3200, 1080, false), 90))]);
        assert_eq!(admit(before.clone()).await, before);
    }

    /// Seen live: two providers answer a corrupt image with a 400, and history
    /// resends it, so every later request fails the same way.
    #[tokio::test]
    async fn an_image_that_cannot_be_decoded_is_never_admitted() {
        let fake = b"\x89PNG\r\n\x1a\nnot really".to_vec();
        let real = png(&sheet(64, 64, false));
        let truncated = real[..real.len() / 2].to_vec();

        let out = admit(done(&[("image/png", fake), ("image/png", truncated)])).await;

        assert!(out.images.is_empty(), "{}", out.images.len());
        assert!(
            out.text
                .contains("image 1 of 2: not sent: it could not be decoded"),
            "{}",
            out.text
        );
        assert!(out.text.contains("image 2 of 2: not sent"), "{}", out.text);
    }

    /// An SVG, or anything else no provider takes as an image, would be
    /// refused on every request after it.
    #[tokio::test]
    async fn an_unknown_format_is_not_admitted() {
        let out = admit(done(&[("image/svg+xml", b"<svg/>".to_vec())])).await;
        assert!(out.images.is_empty());
        assert!(
            out.text.contains("not a PNG, JPEG, GIF or WebP"),
            "{}",
            out.text
        );
    }

    /// Not every provider takes GIF or WebP; every provider takes PNG.
    #[tokio::test]
    async fn gif_and_webp_are_converted_to_png_at_their_own_size() {
        let small = sheet(300, 200, false);
        let mut gif = std::io::Cursor::new(Vec::new());
        small.write_to(&mut gif, image::ImageFormat::Gif).unwrap();
        let mut webp = std::io::Cursor::new(Vec::new());
        small.write_to(&mut webp, image::ImageFormat::WebP).unwrap();

        let out = admit(done(&[
            ("image/gif", gif.into_inner()),
            ("image/webp", webp.into_inner()),
        ]))
        .await;

        assert_eq!(out.images.len(), 2);
        for image in &out.images {
            assert_eq!(image.media_type, "image/png");
            assert_eq!(decoded(image).0.dimensions(), (300, 200));
        }
        assert!(out.text.contains("converted to image/png"), "{}", out.text);
    }

    /// A tool that calls a JPEG a PNG would have the provider decode it as
    /// one; the bytes' own magic says what they are.
    #[tokio::test]
    async fn a_mislabeled_image_is_admitted_under_its_real_type() {
        let bytes = jpeg(&sheet(64, 64, false), 85);
        let out = admit(done(&[("image/png", bytes.clone())])).await;
        assert_eq!(out.images[0], encoded("image/jpeg", &bytes));
    }

    // ── view ────────────────────────────────────────────────────────────────

    /// Seen live: 3200-pixel contact sheets at a megabyte each, resent every
    /// step until the request passed a 32 MiB cap.
    #[tokio::test]
    async fn a_large_image_is_sent_as_a_fitted_copy_and_the_request_says_so() {
        let bytes = jpeg(&sheet(3200, 1080, false), 90);
        assert!(bytes.len() > KB500 as usize, "fixture too small to test");
        let history = result(&[("image/jpeg", bytes)]);

        let out = view(history.clone(), limits(Some(2000), Some(KB500))).await;

        let (output, images) = sent(&out);
        let (image, size) = decoded(&images[0]);
        assert_eq!(images[0].media_type, "image/jpeg");
        assert_eq!(image.dimensions(), (2000, 675));
        assert!(size <= KB500 as usize, "{size}");
        assert!(output.starts_with("result\n[image: 3200x1080"), "{output}");
        assert!(output.contains("as 2000x675"), "{output}");
        assert_ne!(out, history, "the view changed");
    }

    /// History keeps the original, so another provider gets its own fit, and
    /// one that takes the original gets the original.
    #[tokio::test]
    async fn a_switch_of_provider_fits_again_from_the_original() {
        let bytes = jpeg(&sheet(3200, 1080, false), 90);
        let history = result(&[("image/jpeg", bytes)]);

        use std::borrow::Cow;
        let no_images = result(&[]);
        assert!(matches!(
            fitted_view(Cow::Borrowed(&no_images), limits(Some(2000), None)).await,
            Cow::Borrowed(_)
        ));
        let small = fitted_view(Cow::Borrowed(&history), limits(Some(2000), Some(KB500))).await;
        assert!(matches!(small, Cow::Owned(_)));
        let large = fitted_view(Cow::Borrowed(&history), limits(Some(4000), None)).await;
        assert!(matches!(large, Cow::Borrowed(_)));
        let wide = view(history.clone(), limits(Some(3000), None)).await;

        assert_eq!(decoded(&sent(&small).1[0]).0.width(), 2000);
        assert_eq!(
            large.as_ref(),
            history.as_slice(),
            "the original fits this provider as it is"
        );
        assert_eq!(sent(&history).0, "result");
        assert_eq!(decoded(&sent(&wide).1[0]).0.width(), 3000);
        assert_eq!(
            view(history.clone(), RequestLimits::default()).await,
            history
        );
    }

    /// A screenshot is a coordinate space: no provider fits below the floor,
    /// so one within it is never rescaled.
    #[tokio::test]
    async fn no_provider_fits_below_the_floor() {
        let bytes = jpeg(&sheet(2400, 600, false), 90);
        let out = view(result(&[("image/jpeg", bytes)]), limits(Some(1000), None)).await;
        assert_eq!(decoded(&sent(&out).1[0]).0.width(), IMAGE_EDGE_FLOOR);
    }

    /// The same copy every step, so the prompt cache holds.
    #[tokio::test]
    async fn every_step_sends_the_same_bytes() {
        let history = result(&[("image/png", png(&sheet(1600, 1000, false)))]);
        let first = view(history.clone(), limits(Some(2000), Some(KB500))).await;
        let second = view(history.clone(), limits(Some(2000), Some(KB500))).await;
        assert_eq!(first, second);
        assert_ne!(first, history);
    }

    /// Screenshots and diagrams are PNGs, and JPEG smears their text.
    #[tokio::test]
    async fn a_scaled_png_that_still_fits_as_a_png_stays_one() {
        let flat = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(2400, 1200, |x, _| {
            image::Rgba([(x / 300 * 30) as u8, 40, 200, 255])
        }));
        let out = view(
            result(&[("image/png", png(&flat))]),
            limits(Some(2000), Some(KB500)),
        )
        .await;
        let image = &sent(&out).1[0];
        assert_eq!(image.media_type, "image/png");
        assert_eq!(decoded(image).0.dimensions(), (2000, 1000));
    }

    #[tokio::test]
    async fn a_heavy_transparent_png_becomes_a_jpeg_on_white() {
        let bytes = png(&sheet(1600, 1000, true));
        assert!(bytes.len() > KB500 as usize, "fixture too small to test");
        let out = view(
            result(&[("image/png", bytes)]),
            limits(Some(2000), Some(KB500)),
        )
        .await;
        let image = &sent(&out).1[0];
        let (decoded, size) = decoded(image);
        assert_eq!(image.media_type, "image/jpeg");
        assert!(size <= KB500 as usize, "{size}");
        let corner = decoded.to_rgb8().get_pixel(2, 2).0;
        assert!(
            corner.iter().all(|c| *c > 240),
            "transparent became {corner:?}"
        );
    }

    /// Under the edge but over the bytes: the pixels stay where they were.
    #[tokio::test]
    async fn an_image_heavy_only_in_bytes_keeps_every_pixel_where_it_was() {
        let bytes = png(&sheet(1280, 800, false));
        assert!(bytes.len() > KB500 as usize, "fixture too small to test");
        let out = view(
            result(&[("image/png", bytes)]),
            limits(Some(2000), Some(KB500)),
        )
        .await;
        let (output, images) = sent(&out);
        let (image, size) = decoded(&images[0]);
        assert_eq!(image.dimensions(), (1280, 800));
        assert!(size <= KB500 as usize, "{size}");
        assert!(output.contains("re-encoded as image/jpeg"), "{output}");
    }

    /// Seen in the lab: a 288 KB JPEG at 3200 pixels came back as 368 KB at
    /// 2000, re-encoded at a higher quality than it was saved with.
    #[tokio::test]
    async fn a_fitted_copy_never_costs_more_than_the_original() {
        let bytes = jpeg(&sheet(3200, 900, false), 20);
        assert!(
            bytes.len() < KB500 as usize,
            "fixture must already fit in bytes"
        );
        let out = view(
            result(&[("image/jpeg", bytes.clone())]),
            limits(Some(2000), Some(KB500)),
        )
        .await;
        let (image, size) = decoded(&sent(&out).1[0]);
        assert_eq!(image.width(), 2000);
        assert!(size <= bytes.len(), "{size} > {}", bytes.len());
    }

    #[tokio::test]
    async fn several_images_are_numbered_and_only_changed_ones_noted() {
        let small = jpeg(&sheet(640, 400, false), 85);
        let large = jpeg(&sheet(3200, 1080, false), 90);
        let out = view(
            result(&[("image/jpeg", small), ("image/jpeg", large)]),
            limits(Some(2000), Some(KB500)),
        )
        .await;
        let (output, images) = sent(&out);
        assert_eq!(images.len(), 2);
        assert!(!output.contains("image 1 of 2"), "{output}");
        assert!(output.contains("[image 2 of 2: 3200x1080"), "{output}");
    }

    #[tokio::test]
    async fn tiny_wide_grayscale_jpeg_terminates_without_spinning_at_1x1() {
        use image::ImageEncoder;
        let mut bytes = Vec::new();
        let luma = vec![128u8; 2600 * 8];
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 75)
            .write_image(&luma, 2600, 8, image::ExtendedColorType::L8)
            .unwrap();
        assert!(bytes.len() < 600, "fixture was {} bytes", bytes.len());

        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            view(
                result(&[("image/jpeg", bytes.clone())]),
                limits(Some(2000), Some(KB500)),
            ),
        )
        .await
        .expect("fit_image must terminate");
        let (image, size) = decoded(&sent(&out).1[0]);
        assert_eq!(image.dimensions(), (2000, 6));
        assert!(size <= KB500 as usize);

        let unbounded = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            view(
                result(&[("image/jpeg", bytes.clone())]),
                limits(Some(2000), None),
            ),
        )
        .await
        .expect("fit_image must terminate without max_bytes");
        assert_eq!(decoded(&sent(&unbounded).1[0]).0.dimensions(), (2000, 6));

        // Even an impossible byte cap smaller than any JPEG header terminates.
        let impossible = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            view(
                result(&[("image/jpeg", bytes)]),
                limits(Some(2000), Some(100)),
            ),
        )
        .await
        .expect("fit_image must terminate on impossible max_bytes");
        assert_eq!(sent(&impossible).1.len(), 1);
    }
}
