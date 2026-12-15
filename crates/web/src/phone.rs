//! The live phone pane's server side: which phones there are, and a
//! WebSocket per viewer carrying the phone's video out and a person's touches,
//! keys and text in.
//!
//! The phone is the machine's, not a conversation's: one USB port, one screen.
//! So unlike the browser pane this is not scoped to a conversation or agent;
//! every viewer sees the same phone, and whoever takes control takes it from
//! every agent (see [`bruh_phone::live`]).
//!
//! Video is the phone encoder's H.264 as scrcpy delivers it, Annex B, passed
//! through untouched: the page decodes it with WebCodecs. Each binary message
//! is one packet — a flags byte (1 configuration, 2 key frame), the
//! presentation time in microseconds as 8 big-endian bytes, then the packet.
//! Everything else is JSON text.

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use bruh_phone::live::{self, Frame, Holder, msg};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

use crate::Server;

/// The largest message a viewer may send: a touch is tens of bytes, pasted
/// text is the only large one.
pub(crate) const MAX_INPUT: usize = 64 << 10;

pub(crate) async fn devices(State(_server): State<Arc<Server>>) -> Response {
    let Some(hub) = live::hub() else {
        return axum::Json(json!({ "available": false, "devices": [] })).into_response();
    };
    let adb = bruh_phone::adb::Adb::at(hub.adb().to_path_buf());
    let listed = match bruh_phone::adb::Bridge::devices(&adb).await {
        Ok(out) => bruh_phone::adb::parse_devices(&out),
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, format!("adb: {e:#}")).into_response();
        }
    };
    let devices: Vec<_> = listed
        .iter()
        .map(|d| {
            json!({
                "serial": d.serial,
                "name": d.model.as_deref().map(|m| m.replace('_', " ")).unwrap_or_else(|| d.serial.clone()),
                "state": d.state,
                "human": hub.holder(&d.serial) != Holder::Agent,
            })
        })
        .collect();
    axum::Json(json!({ "available": true, "devices": devices })).into_response()
}

#[derive(Deserialize)]
pub(crate) struct StreamQuery {
    serial: String,
    /// `0` for a viewer showing still frames: no video packets, only
    /// control and session messages.
    video: Option<u8>,
}

fn valid_serial(serial: &str) -> bool {
    !serial.is_empty()
        && serial.len() <= 128
        && serial
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".:-_".contains(c))
}

#[derive(Deserialize)]
pub(crate) struct FrameQuery {
    serial: String,
    /// The fingerprint of the frame the viewer has: `204` when unchanged.
    since: Option<String>,
}

/// One still of the phone's screen as JPEG, for viewers that cannot decode
/// the video (Firefox for Android has no WebCodecs video decoder). Scaled to
/// the video's longest edge so input coordinates are the same in both modes.
pub(crate) async fn frame(
    State(_server): State<Arc<Server>>,
    Query(query): Query<FrameQuery>,
) -> Response {
    let Some(hub) = live::hub() else {
        return (StatusCode::NOT_FOUND, "this machine has no adb").into_response();
    };
    if !valid_serial(&query.serial) {
        return (StatusCode::BAD_REQUEST, "not a phone serial").into_response();
    }
    let adb = bruh_phone::adb::Adb::at(hub.adb().to_path_buf());
    let png = match bruh_phone::adb::Bridge::exec_out(&adb, &query.serial, "screencap -p").await {
        Ok(png) => png,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response(),
    };
    let print = {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in &png {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        format!("{hash:016x}")
    };
    if png.is_empty() {
        // Android captures nothing of a secure window. 423 tells the pane to
        // keep the phone operable — the person may be the one who has to
        // tap "Use PIN" — rather than to show an error.
        return (
            StatusCode::LOCKED,
            "The phone is showing a protected screen (PIN or fingerprint prompt, or an app that forbids capture); Android does not let it be seen. You can still tap it.",
        )
            .into_response();
    }
    if query.since.as_deref() == Some(print.as_str()) {
        return (StatusCode::NO_CONTENT, [("x-frame", print)]).into_response();
    }
    let jpeg = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
        let img = image::load_from_memory_with_format(&png, image::ImageFormat::Png)?;
        let longest = img.width().max(img.height()).max(1);
        let img = if longest > 1280 {
            let s = 1280.0 / f64::from(longest);
            img.resize_exact(
                (f64::from(img.width()) * s).round() as u32,
                (f64::from(img.height()) * s).round() as u32,
                image::imageops::FilterType::Triangle,
            )
        } else {
            img
        };
        let mut out = std::io::Cursor::new(Vec::new());
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 70)
            .encode_image(&img.to_rgb8())?;
        Ok(out.into_inner())
    })
    .await;
    match jpeg {
        Ok(Ok(bytes)) => (
            [
                ("content-type", "image/jpeg".to_string()),
                ("x-frame", print),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) => (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

pub(crate) async fn stream(
    State(_server): State<Arc<Server>>,
    Query(query): Query<StreamQuery>,
    upgrade: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    let Some(hub) = live::hub() else {
        return (StatusCode::NOT_FOUND, "this machine has no adb").into_response();
    };
    if !valid_serial(&query.serial) {
        return (StatusCode::BAD_REQUEST, "not a phone serial").into_response();
    }
    upgrade
        .max_message_size(MAX_INPUT)
        .max_frame_size(MAX_INPUT)
        .on_upgrade(move |socket| serve(socket, hub, query.serial, query.video != Some(0)))
}

/// What a viewer sends.
#[derive(Debug)]
enum Input {
    Take,
    Release,
    Touch {
        action: String,
        x: f64,
        y: f64,
    },
    Scroll {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    },
    Key {
        key: String,
    },
    Text {
        text: String,
    },
    /// A viewer's own diagnostic, written to the server log.
    Log {
        message: String,
    },
    /// The viewer's decoder restarted and needs a key frame.
    KeyFrame,
}

/// [`Input`] as it arrives. Flat rather than an internally tagged enum: serde
/// buffers a tagged enum's fields, and under `arbitrary_precision` (on in
/// bruh's build) a buffered number is a map that no `f64` accepts.
#[derive(Deserialize)]
struct Wire {
    r#type: String,
    action: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    dx: Option<f64>,
    dy: Option<f64>,
    key: Option<String>,
    text: Option<String>,
}

impl Input {
    fn parse(body: &str) -> Option<Input> {
        let w: Wire = serde_json::from_str(body).ok()?;
        Some(match w.r#type.as_str() {
            "take" => Input::Take,
            "release" => Input::Release,
            "touch" => Input::Touch {
                action: w.action?,
                x: w.x?,
                y: w.y?,
            },
            "scroll" => Input::Scroll {
                x: w.x?,
                y: w.y?,
                dx: w.dx.unwrap_or(0.0),
                dy: w.dy.unwrap_or(0.0),
            },
            "key" => Input::Key { key: w.key? },
            "text" => Input::Text { text: w.text? },
            "log" => Input::Log { message: w.text? },
            "key_frame" => Input::KeyFrame,
            _ => return None,
        })
    }
}

async fn text(socket: &mut WebSocket, value: serde_json::Value) -> bool {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .is_ok()
}

fn holder_json(holder: &Holder, viewer: u64) -> serde_json::Value {
    match holder {
        Holder::Agent => json!({ "type": "control", "holder": "agent", "you": false }),
        Holder::Human { viewer: v } => {
            json!({ "type": "control", "holder": "human", "you": *v == viewer })
        }
    }
}

async fn serve(mut socket: WebSocket, hub: Arc<live::Hub>, serial: String, video: bool) {
    let viewer = hub.viewer_id();
    let mirror = match hub.mirror(&serial).await {
        Ok(m) => m,
        Err(e) => {
            text(
                &mut socket,
                json!({ "type": "error", "message": format!("{e:#}") }),
            )
            .await;
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
    };
    let (first, mut rx) = mirror.subscribe().await;
    let mut holder = hub.holder(&serial);
    if !text(&mut socket, holder_json(&holder, viewer)).await {
        return;
    }
    // After a gap (a slow link lagging the broadcast), only a key frame can
    // be decoded again: skip until one, having asked for it.
    let mut want_key = true;
    let mut size = mirror.size();
    for frame in first {
        if !video && matches!(frame, Frame::Packet { .. }) {
            continue;
        }
        if !forward(&mut socket, &frame, &mut want_key, &mut size).await {
            return;
        }
    }
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut paste_seq = 0u64;
    loop {
        tokio::select! {
            frame = rx.recv() => match frame {
                Ok(frame) => {
                    if let Frame::Ended { why } = &frame {
                        text(&mut socket, json!({ "type": "error", "message": why })).await;
                        break;
                    }
                    if !video && matches!(frame, Frame::Packet { .. }) {
                        continue;
                    }
                    if !forward(&mut socket, &frame, &mut want_key, &mut size).await {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) if !video => {}
                Err(RecvError::Lagged(_)) => {
                    want_key = true;
                    let _ = mirror.send(vec![msg::RESET_VIDEO]).await;
                }
                Err(RecvError::Closed) => break,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(body))) => {
                    let Some(input) = Input::parse(&body) else {
                        continue;
                    };
                    match input {
                        Input::Take => hub.take(&serial, viewer),
                        Input::Release => {
                            hub.release(&serial);
                        }
                        Input::KeyFrame => {
                            want_key = true;
                            let _ = mirror.send(vec![msg::RESET_VIDEO]).await;
                        }
                        Input::Log { message } => {
                            let line: String = message.chars().take(500).collect();
                            eprintln!("phone: viewer {viewer}: {line}");
                        }
                        other => {
                            // Input from a viewer that does not hold the phone
                            // is dropped: watching is not driving.
                            if hub.holder(&serial) != (Holder::Human { viewer }) {
                                continue;
                            }
                            let Some(video) = size else { continue };
                            for m in translate(other, video, &mut paste_seq) {
                                if mirror.send(m).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    let now = hub.holder(&serial);
                    if now != holder {
                        holder = now;
                        if !text(&mut socket, holder_json(&holder, viewer)).await {
                            break;
                        }
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            _ = tick.tick() => {
                let now = hub.holder(&serial);
                if now != holder {
                    holder = now;
                    if !text(&mut socket, holder_json(&holder, viewer)).await {
                        break;
                    }
                }
            }
        }
    }
    // A viewer leaving does not hand the phone back: like the browser, a
    // dropped connection leaves it paused with the person, never silently
    // back with the agent. Any viewer can return it.
}

async fn forward(
    socket: &mut WebSocket,
    frame: &Frame,
    want_key: &mut bool,
    size: &mut Option<(u32, u32)>,
) -> bool {
    match frame {
        Frame::Session { width, height } => {
            *size = Some((*width, *height));
            text(
                socket,
                json!({ "type": "session", "width": width, "height": height }),
            )
            .await
        }
        Frame::Packet {
            config,
            key,
            pts,
            data,
        } => {
            if !config && *want_key && !key {
                return true;
            }
            if *key {
                *want_key = false;
            }
            let mut out = Vec::with_capacity(9 + data.len());
            out.push(u8::from(*config) | u8::from(*key) << 1);
            out.extend_from_slice(&pts.to_be_bytes());
            out.extend_from_slice(data);
            socket.send(Message::Binary(out.into())).await.is_ok()
        }
        Frame::Ended { .. } => true,
    }
}

/// A viewer's input as scrcpy control messages. Coordinates arrive in the
/// video's space, which is the space scrcpy expects them in.
fn translate(input: Input, video: (u32, u32), paste_seq: &mut u64) -> Vec<Vec<u8>> {
    let clamp = |v: f64, max: u32| (v.round() as i64).clamp(0, i64::from(max) - 1) as i32;
    match input {
        Input::Touch { action, x, y } => {
            let action = match action.as_str() {
                "down" => msg::DOWN,
                "move" => msg::MOVE,
                "up" => msg::UP,
                _ => return Vec::new(),
            };
            vec![msg::touch(
                action,
                clamp(x, video.0),
                clamp(y, video.1),
                video,
            )]
        }
        Input::Scroll { x, y, dx, dy } => vec![msg::scroll(
            clamp(x, video.0),
            clamp(y, video.1),
            video,
            dx.clamp(-16.0, 16.0) as f32,
            dy.clamp(-16.0, 16.0) as f32,
        )],
        Input::Key { key } => match msg::keycode(&key) {
            Some(code) => vec![msg::key(true, code), msg::key(false, code)],
            None => Vec::new(),
        },
        Input::Text { text } => {
            if text.is_empty() {
                return Vec::new();
            }
            // The key map types ASCII; anything else goes by the clipboard.
            if text.is_ascii() && text.len() <= 300 {
                vec![msg::text(&text)]
            } else {
                *paste_seq += 1;
                vec![msg::paste(*paste_seq, &text)]
            }
        }
        Input::Take | Input::Release | Input::Log { .. } | Input::KeyFrame => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_input_parses_and_translates() {
        let mut seq = 0;
        let touch = Input::parse(r#"{"type":"touch","action":"down","x":10.4,"y":2000}"#).unwrap();
        let m = translate(touch, (640, 1280), &mut seq);
        assert_eq!(m.len(), 1);
        assert_eq!(&m[0][10..14], &10i32.to_be_bytes());
        assert_eq!(
            &m[0][14..18],
            &1279i32.to_be_bytes(),
            "clamped into the video"
        );
        let key = Input::parse(r#"{"type":"key","key":"back"}"#).unwrap();
        assert_eq!(translate(key, (1, 1), &mut seq).len(), 2, "down and up");
        let unknown = Input::parse(r#"{"type":"key","key":"F13"}"#).unwrap();
        assert!(translate(unknown, (1, 1), &mut seq).is_empty());
        let text = Input::parse(r#"{"type":"text","text":"ü"}"#).unwrap();
        assert_eq!(translate(text, (1, 1), &mut seq)[0][0], 9, "pasted");
        assert_eq!(seq, 1);
        assert!(Input::parse(r#"{"type":"reboot"}"#).is_none());
        assert!(Input::parse(r#"{"type":"touch","x":1}"#).is_none());
    }
}
