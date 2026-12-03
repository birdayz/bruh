//! A WebSocket client, in the subset Firefox's BiDi endpoint needs.
//!
//! Localhost, plaintext, one peer that this process spawned itself, no
//! extensions and no subprotocol. That subset is this file; a library would
//! bring permessage-deflate, TLS, a server, and a dependency tree to carry
//! them, none of which reaches a socket to our own child.
//!
//! Two things are deliberately not done, and both are safe only because of
//! where this connects:
//!
//! - **`Sec-WebSocket-Accept` is not verified.** The digest exists so a client
//!   can tell a real endpoint from a confused HTTP server or a caching proxy.
//!   There is no proxy on a loopback socket to a child whose port this process
//!   read from that child's own stderr. Verifying it would cost a SHA-1
//!   dependency to re-confirm what the `101` already established.
//! - **Masking is not cryptographically random.** Masking defends
//!   intermediaries against cache poisoning. There are no intermediaries here.

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf,
};
use tokio::net::TcpStream;

use crate::bidi::{Inbound, Sink, Source};

/// The largest message that is held. A screenshot is about a megabyte, and
/// nothing the tool asks for approaches this — but a page can log hundreds of
/// megabytes in one console call, and that arrives here as an event. Larger
/// messages are read through and dropped, not refused: refusing ends the
/// session, and the session is the browser.
const MAX_MESSAGE: u64 = 64 << 20;

/// A header claiming more than this is not a large message but a desynced
/// stream. Reading it through would wait for gigabytes that are not coming,
/// and allocating it would be worse.
const MAX_SKIP: u64 = 4 << 30;

/// How much of a dropped message is kept: enough to tell a reply from an
/// event, and which.
const HEAD_KEEP: usize = 1024;

/// Cap the handshake response. A peer that sends no header terminator is not
/// going to start.
const MAX_HANDSHAKE: usize = 8 << 10;

pub type Reader = BufReader<ReadHalf<TcpStream>>;
pub type Writer = WriteHalf<TcpStream>;

/// Connect to a `ws://host:port/path` URL and complete the upgrade within the
/// default protocol timeout.
pub async fn connect(url: &str) -> Result<(WsSink<Writer>, WsSource<Reader>)> {
    connect_within(url, crate::bidi::DEFAULT_TIMEOUT).await
}

/// Connect to a `ws://host:port/path` URL and complete the upgrade within
/// `within`.
pub async fn connect_within(
    url: &str,
    within: std::time::Duration,
) -> Result<(WsSink<Writer>, WsSource<Reader>)> {
    tokio::time::timeout(within, connect_inner(url))
        .await
        .map_err(|_| anyhow!("websocket connect/handshake timed out after {within:?}"))?
}

async fn connect_inner(url: &str) -> Result<(WsSink<Writer>, WsSource<Reader>)> {
    let (authority, path) = split(url)?;
    let stream = TcpStream::connect(&authority).await?;
    // Commands are small and latency-sensitive: a click waiting on Nagle is a
    // click that looks like a slow browser.
    stream.set_nodelay(true)?;

    let (r, mut w) = tokio::io::split(stream);
    let mut r = BufReader::new(r);

    let key = base64::engine::general_purpose::STANDARD.encode(nonce::<16>());
    let request = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    w.write_all(request.as_bytes()).await?;
    w.flush().await?;
    read_upgrade(&mut r).await?;

    Ok((WsSink { w }, WsSource::new(r)))
}

/// Split `ws://127.0.0.1:9222/session` into authority and path.
fn split(url: &str) -> Result<(String, String)> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| anyhow::anyhow!("not a ws:// url: {url}"))?;
    match rest.find('/') {
        Some(at) => Ok((rest[..at].to_string(), rest[at..].to_string())),
        None => Ok((rest.to_string(), "/".to_string())),
    }
}

/// Bytes that differ per connection and frame. Not a secret — see the module
/// note — but never all zero: Firefox's `WebSocketChannel::ProcessInput`
/// rejects a client frame whose 32-bit mask is `0` and aborts the connection.
fn nonce<const N: usize>() -> [u8; N] {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    nonce_from(
        nanos,
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    )
}

fn nonce_from<const N: usize>(nanos: u128, pid: u32, seq: u64) -> [u8; N] {
    let mut state = (nanos as u64)
        ^ ((nanos >> 64) as u64)
        ^ u64::from(pid).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ seq.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mut out = [0u8; N];
    for chunk in out.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let bytes = z.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    if out.iter().all(|&b| b == 0)
        && let Some(first) = out.first_mut()
    {
        *first = 1;
    }
    out
}

async fn read_upgrade<R: AsyncRead + Unpin>(r: &mut R) -> Result<()> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > MAX_HANDSHAKE {
            bail!("websocket handshake response never ended");
        }
        if r.read_exact(&mut byte).await.is_err() {
            bail!("connection closed during the websocket handshake");
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let status = head.lines().next().unwrap_or_default();
    if !status.contains(" 101") {
        bail!("websocket upgrade refused: {status}");
    }
    Ok(())
}

pub struct WsSink<W> {
    w: W,
}

#[async_trait::async_trait]
impl<W: AsyncWrite + Unpin + Send + 'static> Sink for WsSink<W> {
    async fn send(&mut self, text: String) -> Result<()> {
        let payload = text.as_bytes();
        let n = payload.len();
        let mut frame = Vec::with_capacity(n + 14);
        frame.push(0x81); // FIN, text
        let mask = nonce::<4>();
        // The mask bit is always set: every client-to-server frame must be
        // masked, and a server is entitled to hang up over it.
        if n < 126 {
            frame.push(0x80 | n as u8);
        } else if let Ok(short) = u16::try_from(n) {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&short.to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.w.write_all(&frame).await?;
        self.w.flush().await?;
        Ok(())
    }
}

pub struct WsSource<R> {
    r: R,
    /// Fragments of a message whose final frame has not arrived. A screenshot
    /// is big enough that the peer is entitled to split it, and a client that
    /// treats every frame as a message parses half a JSON document.
    partial: Vec<u8>,
    /// A message over the limit, being read through: its size so far and its
    /// first bytes. Its remaining fragments are dropped as they arrive.
    skipping: Option<(u64, Vec<u8>)>,
    /// `MAX_MESSAGE`, except in tests, which would otherwise need 64 MB of
    /// wire to reach it.
    max_message: u64,
}

impl<R: AsyncRead + Unpin> WsSource<R> {
    fn new(r: R) -> WsSource<R> {
        WsSource {
            r,
            partial: Vec::new(),
            skipping: None,
            max_message: MAX_MESSAGE,
        }
    }

    /// Read one data frame's payload of `len` bytes through without holding
    /// it, keeping only what still fits in the head of the message.
    async fn skip(&mut self, len: u64, mask: Option<[u8; 4]>) -> Result<()> {
        let (bytes, head) = self.skipping.get_or_insert_with(|| {
            // Whatever was already held is the start of this message.
            let mut head = std::mem::take(&mut self.partial);
            let bytes = head.len() as u64;
            head.truncate(HEAD_KEEP);
            (bytes, head)
        });
        let keep = (HEAD_KEEP - head.len()).min(len as usize);
        let mut kept = vec![0u8; keep];
        self.r.read_exact(&mut kept).await.map_err(mid_frame)?;
        if let Some(m) = mask {
            for (i, b) in kept.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        head.extend_from_slice(&kept);

        let rest = len - keep as u64;
        let dropped =
            tokio::io::copy(&mut (&mut self.r).take(rest), &mut tokio::io::sink()).await?;
        if dropped < rest {
            bail!("the connection ended mid-frame");
        }
        *bytes += len;
        Ok(())
    }
}

/// `read_exact` reports a peer that hung up inside a frame as an unexpected
/// end of file, which says nothing about where.
fn mid_frame(e: std::io::Error) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::UnexpectedEof {
        anyhow!("the connection ended mid-frame")
    } else {
        anyhow::Error::from(e)
    }
}

#[async_trait::async_trait]
impl<R: AsyncRead + Unpin + Send + 'static> Source for WsSource<R> {
    async fn recv(&mut self) -> Result<Option<Inbound>> {
        loop {
            let mut head = [0u8; 2];
            // The first byte is read on its own so that end-of-stream can be
            // told apart from a frame cut in half. `read_exact` reports both as
            // `UnexpectedEof`, and they are different events: a clean close is
            // a window someone shut, a truncation is a browser that died
            // mid-write. Reporting the second as the first hides a crash.
            if self.r.read(&mut head[..1]).await? == 0 {
                return Ok(None);
            }
            self.r.read_exact(&mut head[1..]).await.map_err(mid_frame)?;
            let fin = head[0] & 0x80 != 0;
            let opcode = head[0] & 0x0f;
            let masked = head[1] & 0x80 != 0;
            let len = match head[1] & 0x7f {
                126 => {
                    let mut b = [0u8; 2];
                    self.r.read_exact(&mut b).await?;
                    u64::from(u16::from_be_bytes(b))
                }
                127 => {
                    let mut b = [0u8; 8];
                    self.r.read_exact(&mut b).await?;
                    u64::from_be_bytes(b)
                }
                n => u64::from(n),
            };
            if len > MAX_SKIP {
                bail!("websocket frame of {len} bytes refused");
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.r.read_exact(&mut m).await?;
                Some(m)
            } else {
                None
            };

            // A message over the limit is read through and reported, never
            // held: the next message is still a message.
            let data = opcode == 0x0 || opcode == 0x1;
            if data
                && (self.skipping.is_some() || self.partial.len() as u64 + len > self.max_message)
            {
                self.skip(len, mask).await?;
                if fin {
                    let (bytes, head) = self.skipping.take().expect("skip started it");
                    return Ok(Some(Inbound::Oversized {
                        bytes,
                        head: String::from_utf8_lossy(&head).into_owned(),
                    }));
                }
                continue;
            }
            // Only control frames and a binary frame get here over the limit,
            // and neither is legitimately large.
            if len > self.max_message {
                bail!("websocket frame of {len} bytes refused");
            }
            let mut payload = vec![0u8; len as usize];
            self.r.read_exact(&mut payload).await?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }

            match opcode {
                // Continuation or text. Both append; only FIN completes.
                0x0 | 0x1 => {
                    self.partial.extend_from_slice(&payload);
                    if fin {
                        let whole = std::mem::take(&mut self.partial);
                        return Ok(Some(Inbound::Text(String::from_utf8(whole)?)));
                    }
                }
                // BiDi is JSON text. A binary frame means the stream desynced,
                // and carrying on would parse garbage as protocol.
                0x2 => bail!("unexpected binary websocket frame"),
                0x8 => return Ok(None),
                // Firefox's BiDi endpoint sends neither. Ignoring a ping risks
                // nothing worse than a peer that hangs up on us, which reads as
                // a closed browser.
                0x9 | 0xA => {}
                other => bail!("unexpected websocket opcode {other:#x}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    /// Build a frame the way a server does, so the reader is tested against
    /// RFC 6455 as written here rather than against the writer in this file.
    fn frame(opcode: u8, fin: bool, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
        let mut out = vec![if fin { 0x80 | opcode } else { opcode }];
        let masked = if mask.is_some() { 0x80 } else { 0 };
        let n = payload.len();
        if n < 126 {
            out.push(masked | n as u8);
        } else if n <= u16::MAX as usize {
            out.push(masked | 126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            out.push(masked | 127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
        match mask {
            Some(m) => {
                out.extend_from_slice(&m);
                out.extend(payload.iter().enumerate().map(|(i, b)| b ^ m[i % 4]));
            }
            None => out.extend_from_slice(payload),
        }
        out
    }

    /// A source reading from bytes already on the wire.
    fn source_of(bytes: Vec<u8>) -> WsSource<std::io::Cursor<Vec<u8>>> {
        WsSource::new(std::io::Cursor::new(bytes))
    }

    async fn read_one(bytes: Vec<u8>) -> Result<Option<String>> {
        source_of(bytes).recv().await.map(text)
    }

    /// A whole message's text, where one is expected.
    fn text(got: Option<Inbound>) -> Option<String> {
        got.map(|m| match m {
            Inbound::Text(t) => t,
            other => panic!("expected a message, got {other:?}"),
        })
    }

    /// A source that drops anything over `max` bytes, so the limit is
    /// reachable without 64 MB of wire.
    fn capped(bytes: Vec<u8>, max: u64) -> WsSource<std::io::Cursor<Vec<u8>>> {
        let mut source = source_of(bytes);
        source.max_message = max;
        source
    }

    /// What a page logging a novel in one call looks like on the wire.
    fn huge_event(n: usize) -> String {
        format!(
            "{{\"type\":\"event\",\"method\":\"log.entryAdded\",\"params\":{{\"text\":\"{}\"}}}}",
            "x".repeat(n)
        )
    }

    /// The seat map that killed the browser: one message over the limit is
    /// read through, reported with its size and its start, and the message
    /// after it arrives as if nothing happened.
    #[tokio::test]
    async fn an_oversized_message_is_skipped_and_the_next_one_arrives() {
        let event = huge_event(5_000);
        let mut wire = frame(0x1, true, event.as_bytes(), None);
        wire.extend(frame(0x1, true, b"after", None));
        let mut source = capped(wire, 100);

        match source.recv().await.unwrap() {
            Some(Inbound::Oversized { bytes, head }) => {
                assert_eq!(bytes, event.len() as u64);
                assert_eq!(head.len(), HEAD_KEEP);
                assert!(event.starts_with(&head), "head is not the start: {head}");
            }
            other => panic!("expected a skipped message, got {other:?}"),
        }
        assert_eq!(text(source.recv().await.unwrap()).as_deref(), Some("after"));
        assert_eq!(source.recv().await.unwrap(), None);
    }

    /// A message can cross the limit on a later fragment. What was already
    /// held is the start of the head, and every later fragment is dropped.
    #[tokio::test]
    async fn a_fragmented_message_crossing_the_limit_is_skipped_whole() {
        let event = huge_event(3_000);
        let b = event.as_bytes();
        let mut wire = frame(0x1, false, &b[..40], None);
        wire.extend(frame(0x9, true, b"ping", None));
        wire.extend(frame(0x0, false, &b[40..2_000], None));
        wire.extend(frame(0x0, true, &b[2_000..], None));
        wire.extend(frame(0x1, true, b"after", None));
        let mut source = capped(wire, 100);

        match source.recv().await.unwrap() {
            Some(Inbound::Oversized { bytes, head }) => {
                assert_eq!(bytes, event.len() as u64);
                assert_eq!(head, event[..HEAD_KEEP]);
            }
            other => panic!("expected a skipped message, got {other:?}"),
        }
        assert_eq!(text(source.recv().await.unwrap()).as_deref(), Some("after"));
    }

    /// The kept head is unmasked like any payload, or it says nothing.
    #[tokio::test]
    async fn a_skipped_masked_frame_keeps_a_readable_head() {
        let event = huge_event(200);
        let wire = frame(0x1, true, event.as_bytes(), Some([1, 2, 3, 4]));
        match capped(wire, 100).recv().await.unwrap() {
            Some(Inbound::Oversized { head, .. }) => assert_eq!(head, event),
            other => panic!("expected a skipped message, got {other:?}"),
        }
    }

    /// Skipping does not make a truncated stream look complete.
    #[tokio::test]
    async fn a_skipped_frame_cut_short_is_still_an_error() {
        let event = huge_event(5_000);
        let full = frame(0x1, true, event.as_bytes(), None);
        for cut in [full.len() / 2, full.len() - 1] {
            let err = capped(full[..cut].to_vec(), 100).recv().await.unwrap_err();
            assert!(err.to_string().contains("mid-frame"), "{err}");
        }
    }

    #[tokio::test]
    async fn reads_a_single_text_frame() {
        let got = read_one(frame(0x1, true, b"{\"id\":1}", None))
            .await
            .unwrap();
        assert_eq!(got.as_deref(), Some("{\"id\":1}"));
    }

    /// A screenshot is big enough that the peer is entitled to split it. A
    /// client that treats every frame as a message parses half a document.
    #[tokio::test]
    async fn reassembles_a_fragmented_message() {
        let mut wire = frame(0x1, false, b"{\"da", None);
        wire.extend(frame(0x0, false, b"ta\":\"AB", None));
        wire.extend(frame(0x0, true, b"C\"}", None));

        let got = read_one(wire).await.unwrap();

        assert_eq!(got.as_deref(), Some("{\"data\":\"ABC\"}"));
    }

    /// Both extended length forms, at their exact boundaries.
    #[tokio::test]
    async fn reads_every_length_encoding() {
        for n in [0usize, 1, 125, 126, 127, 65_535, 65_536, 200_000] {
            let payload = "x".repeat(n);
            let got = read_one(frame(0x1, true, payload.as_bytes(), None))
                .await
                .unwrap();
            assert_eq!(got.as_deref(), Some(payload.as_str()), "length {n}");
        }
    }

    /// Servers must not mask, but unmasking anyway is two lines and the
    /// alternative is silent garbage.
    #[tokio::test]
    async fn unmasks_a_masked_server_frame() {
        let got = read_one(frame(0x1, true, b"hello", Some([0xde, 0xad, 0xbe, 0xef])))
            .await
            .unwrap();
        assert_eq!(got.as_deref(), Some("hello"));
    }

    #[tokio::test]
    async fn control_frames_are_skipped_and_the_message_still_arrives() {
        let mut wire = frame(0x9, true, b"ping", None);
        wire.extend(frame(0xA, true, b"pong", None));
        wire.extend(frame(0x1, true, b"after", None));

        let got = read_one(wire).await.unwrap();

        assert_eq!(got.as_deref(), Some("after"));
    }

    #[tokio::test]
    async fn a_close_frame_ends_the_stream() {
        assert_eq!(read_one(frame(0x8, true, b"", None)).await.unwrap(), None);
    }

    /// End of stream between messages is a closed browser, not a failure.
    #[tokio::test]
    async fn a_clean_end_of_stream_is_not_an_error() {
        assert_eq!(read_one(Vec::new()).await.unwrap(), None);
    }

    /// End of stream *inside* a frame is a failure: pretending the session
    /// ended cleanly would hide a truncated answer.
    #[tokio::test]
    async fn a_truncated_frame_is_an_error() {
        let full = frame(0x1, true, b"abcdefghij", None);
        for cut in 1..full.len() {
            let err = read_one(full[..cut].to_vec()).await;
            assert!(err.is_err(), "a frame cut at {cut} bytes was accepted");
        }
    }

    /// BiDi is JSON text. A binary frame means the stream desynced, and
    /// carrying on would parse whatever came next as protocol.
    #[tokio::test]
    async fn a_binary_frame_is_refused() {
        let err = read_one(frame(0x2, true, b"\x00\x01", None))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("binary"), "{err}");
    }

    #[tokio::test]
    async fn a_reserved_opcode_is_refused() {
        let err = read_one(frame(0x7, true, b"", None)).await.unwrap_err();
        assert!(err.to_string().contains("opcode"), "{err}");
    }

    /// A header claiming four exabytes must be refused, not allocated. The
    /// test finishing at all is the assertion.
    #[tokio::test]
    async fn an_absurd_length_is_refused_without_allocating_it() {
        let mut wire = vec![0x81, 127];
        wire.extend_from_slice(&u64::MAX.to_be_bytes());
        let err = read_one(wire).await.unwrap_err();
        assert!(
            err.to_string().contains("refused") || err.to_string().contains("larger"),
            "{err}"
        );
    }

    /// Invalid UTF-8 in a text frame is a protocol violation, and silently
    /// replacing bytes would corrupt a screenshot's base64.
    #[tokio::test]
    async fn invalid_utf8_in_a_text_frame_is_an_error() {
        assert!(
            read_one(frame(0x1, true, &[0xff, 0xfe], None))
                .await
                .is_err()
        );
    }

    /// Every client frame must be masked, and the mask must actually be
    /// applied — a server is entitled to hang up over either.
    #[tokio::test]
    async fn writes_a_masked_fin_text_frame() {
        let (mine, mut theirs) = duplex(1 << 16);
        let mut sink = WsSink { w: mine };
        sink.send("hello".into()).await.unwrap();

        let mut head = [0u8; 2];
        theirs.read_exact(&mut head).await.unwrap();
        assert_eq!(head[0], 0x81, "not a FIN text frame");
        assert_eq!(head[1] & 0x80, 0x80, "frame was not masked");
        assert_eq!(head[1] & 0x7f, 5, "wrong length");

        let mut mask = [0u8; 4];
        theirs.read_exact(&mut mask).await.unwrap();
        assert_ne!(
            mask,
            [0, 0, 0, 0],
            "an all-zero mask leaves the payload bare"
        );

        let mut payload = [0u8; 5];
        theirs.read_exact(&mut payload).await.unwrap();
        let plain: Vec<u8> = payload
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ mask[i % 4])
            .collect();
        assert_eq!(plain, b"hello");
        // Masked, therefore not readable off the wire as-is.
        assert_ne!(&payload[..], b"hello");
    }

    /// The two extended length forms on the way out, at their boundaries.
    #[tokio::test]
    async fn writes_the_right_length_encoding_for_every_size() {
        for (n, marker, extra) in [
            (125usize, 125u8, 0usize),
            (126, 126, 2),
            (65_535, 126, 2),
            (65_536, 127, 8),
        ] {
            let (mine, mut theirs) = duplex(1 << 20);
            let mut sink = WsSink { w: mine };
            sink.send("x".repeat(n)).await.unwrap();

            let mut head = [0u8; 2];
            theirs.read_exact(&mut head).await.unwrap();
            assert_eq!(head[1] & 0x7f, marker, "length {n} used the wrong marker");

            let mut rest = vec![0u8; extra + 4 + n];
            theirs.read_exact(&mut rest).await.unwrap();
            let claimed = match extra {
                2 => u64::from(u16::from_be_bytes([rest[0], rest[1]])),
                8 => u64::from_be_bytes(rest[..8].try_into().unwrap()),
                _ => u64::from(marker),
            };
            assert_eq!(claimed as usize, n, "length {n} was announced wrong");
        }
    }

    /// What the reader and the writer agree on has to be what the wire says,
    /// in both directions, at a size a real screenshot reaches.
    #[tokio::test]
    async fn round_trips_a_screenshot_sized_message() {
        // Deliberately smaller than the message: this only completes if the
        // writer and reader interleave rather than buffering it whole.
        let (mine, theirs) = duplex(4096);
        let mut sink = WsSink { w: mine };
        let mut source = WsSource::new(theirs);

        let payload = format!("{{\"data\":\"{}\"}}", "QUJD".repeat(100_000));
        let sent = payload.clone();
        let writer = tokio::spawn(async move { sink.send(sent).await });

        let got = text(source.recv().await.unwrap());

        writer.await.unwrap().unwrap();
        assert_eq!(got, Some(payload));
    }

    #[tokio::test]
    async fn round_trips_text_that_is_not_ascii() {
        let (mine, theirs) = duplex(1 << 16);
        let mut sink = WsSink { w: mine };
        let mut source = WsSource::new(theirs);

        let payload = "🦀 ünïcödé 中文 \u{1F680}".to_string();
        sink.send(payload.clone()).await.unwrap();

        assert_eq!(text(source.recv().await.unwrap()), Some(payload));
    }

    #[tokio::test]
    async fn a_source_keeps_reading_after_a_message() {
        let mut wire = frame(0x1, true, "one".as_bytes(), None);
        wire.extend(frame(0x1, true, "two".as_bytes(), None));
        let mut source = source_of(wire);

        assert_eq!(text(source.recv().await.unwrap()).as_deref(), Some("one"));
        assert_eq!(text(source.recv().await.unwrap()).as_deref(), Some("two"));
        assert_eq!(source.recv().await.unwrap(), None);
    }

    #[tokio::test]
    async fn accepts_the_upgrade_and_keeps_what_followed_it() {
        // A server is free to put the 101 and its first frame in one write. The
        // buffered reader has to hand those bytes to the frame parser, not eat
        // them with the headers.
        let mut wire = b"HTTP/1.1 101 Switching Protocols\r\n\
                         Upgrade: websocket\r\n\
                         Connection: Upgrade\r\n\
                         Sec-WebSocket-Accept: whatever\r\n\r\n"
            .to_vec();
        wire.extend(frame(0x1, true, b"first", None));

        let mut r = BufReader::new(std::io::Cursor::new(wire));
        read_upgrade(&mut r).await.unwrap();
        let mut source = WsSource::new(r);

        assert_eq!(text(source.recv().await.unwrap()).as_deref(), Some("first"));
    }

    #[tokio::test]
    async fn a_refused_upgrade_says_what_the_server_said() {
        let wire = b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec();
        let err = read_upgrade(&mut BufReader::new(std::io::Cursor::new(wire)))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"), "{err}");
    }

    /// A peer that never sends the header terminator must not be waited on
    /// forever, and must not grow the process while it fails to.
    #[tokio::test]
    async fn an_endless_handshake_response_is_capped() {
        let wire = vec![b'x'; MAX_HANDSHAKE * 2];
        let err = read_upgrade(&mut BufReader::new(std::io::Cursor::new(wire)))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("never ended"), "{err}");
    }

    #[tokio::test]
    async fn a_connection_closed_mid_handshake_is_reported_as_such() {
        let wire = b"HTTP/1.1 101 Switch".to_vec();
        let err = read_upgrade(&mut BufReader::new(std::io::Cursor::new(wire)))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("closed"), "{err}");
    }

    /// Every size against every split point, over a deterministic spread of
    /// payloads. Hand-picked cases test what the author thought of; this tests
    /// the boundaries between them — the 126th byte, the 65,536th, a fragment
    /// that ends mid-multibyte-character.
    #[tokio::test]
    async fn round_trips_every_awkward_size_and_split() {
        // A pattern with multibyte characters at irregular intervals, so
        // fragment boundaries land inside them.
        let pattern: String = "aä🦀b€c".repeat(20_000);

        for size in [
            0, 1, 2, 125, 126, 127, 128, 1024, 65_534, 65_535, 65_536, 65_537, 200_000,
        ] {
            let mut at = size.min(pattern.len());
            while !pattern.is_char_boundary(at) {
                at -= 1;
            }
            let payload = &pattern[..at];

            // Whole, then in two frames split at several points inside it.
            let mut wires = vec![frame(0x1, true, payload.as_bytes(), None)];
            for divisor in [2, 3, 7] {
                let cut = payload.len() / divisor;
                let mut wire = frame(0x1, false, &payload.as_bytes()[..cut], None);
                wire.extend(frame(0x0, true, &payload.as_bytes()[cut..], None));
                wires.push(wire);
            }

            for wire in wires {
                let got = read_one(wire).await.unwrap();
                assert_eq!(got.as_deref(), Some(payload), "size {size}");
            }

            // And through the writer, which is the other half of the contract.
            let (mine, theirs) = duplex(8192);
            let mut sink = WsSink { w: mine };
            let mut source = WsSource::new(theirs);
            let sent = payload.to_string();
            let writer = tokio::spawn(async move { sink.send(sent).await });
            assert_eq!(
                text(source.recv().await.unwrap()).as_deref(),
                Some(payload),
                "size {size}"
            );
            writer.await.unwrap().unwrap();
        }
    }

    #[test]
    fn splits_a_url_into_authority_and_path() {
        assert_eq!(
            split("ws://127.0.0.1:9222/session").unwrap(),
            ("127.0.0.1:9222".into(), "/session".into())
        );
        // No path is still a request target.
        assert_eq!(
            split("ws://localhost:1").unwrap(),
            ("localhost:1".into(), "/".into())
        );
        assert_eq!(
            split("ws://h:1/a/b?c=d").unwrap(),
            ("h:1".into(), "/a/b?c=d".into())
        );
        // TLS is not something this connects over, so it is not something it
        // should silently pretend to do.
        assert!(split("wss://h:1/session").is_err());
        assert!(split("http://h:1/session").is_err());
    }

    #[test]
    fn a_nonce_is_the_right_size_and_not_all_zero() {
        let key = nonce::<16>();
        assert_eq!(key.len(), 16);
        assert!(key.iter().any(|b| *b != 0));
        let mask = nonce::<4>();
        assert!(mask.iter().any(|b| *b != 0));

        // Regression: rotating a u128 timestamp left shifted its high zero
        // bits into bytes 1..3, and a pid divisible by 128 (such as 24320)
        // left bytes 1..3 zero, producing a [0, 0, 0, 0] mask whenever the
        // low timestamp byte was 0 — which Firefox's WebSocket server rejects.
        for pid in [0, 1, 128, 256, 24_320, u32::MAX] {
            for low in 0..=255u128 {
                for seq in [0, 1, 2, 255, 256] {
                    let mask = nonce_from::<4>((1_794_205_560_000_000_000 & !0xff) | low, pid, seq);
                    assert!(
                        mask.iter().any(|&b| b != 0),
                        "all-zero mask for pid={pid} low={low} seq={seq}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn silent_peer_times_out_during_websocket_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        });

        let err = connect_within(
            &format!("ws://{addr}/session"),
            std::time::Duration::from_millis(50),
        )
        .await
        .err()
        .expect("silent peer must time out");
        assert!(err.to_string().contains("timed out"), "{err}");
        server.abort();
    }
}
